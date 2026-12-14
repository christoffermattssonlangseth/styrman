use super::{Mailbox, array, lookup_headers, string, text};
use anyhow::{Context, Result};
use base64::{
    Engine as _,
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
};
use futures_util::{StreamExt, stream};
use serde_json::Value;
use styr_core::mail::{MailMatch, MailMessage, MailNeed};

const HEADERS: &str = "id,internalDate,labelIds,payload(headers)";
const SEARCH_FIELDS: &str = "id,internalDate,snippet,payload(headers)";
const READ_FIELDS: &str = "id,internalDate,payload";

impl Mailbox<'_> {
    async fn gmail_list(&self, query: &str, inbox: bool, size: usize, page: &str) -> Result<Value> {
        let mut url = self.url(&["users", "me", "messages"])?;
        url.query_pairs_mut().extend_pairs([
            ("q", query),
            ("maxResults", &size.to_string()),
            ("fields", "messages(id),nextPageToken"),
        ]);
        if inbox {
            url.query_pairs_mut()
                .append_pair("labelIds", "INBOX")
                .append_pair("labelIds", "UNREAD");
        }
        if !page.is_empty() {
            url.query_pairs_mut().append_pair("pageToken", page);
        }
        self.get(url).await
    }

    async fn gmail_message(&self, id: &str, format: &str, fields: &str) -> Result<Value> {
        let mut url = self.url(&["users", "me", "messages", id])?;
        url.query_pairs_mut()
            .extend_pairs([("format", format), ("fields", fields)]);
        if format == "metadata" {
            url.query_pairs_mut().extend_pairs(
                [
                    "From",
                    "Subject",
                    "To",
                    "Cc",
                    "List-Unsubscribe",
                    "Precedence",
                ]
                .map(|name| ("metadataHeaders", name)),
            );
        }
        self.get(url).await
    }

    pub(super) async fn gmail_search(&self, query: &str, limit: usize) -> Result<Vec<MailMatch>> {
        let mut out = Vec::new();
        let mut page = String::new();
        loop {
            let list = self
                .gmail_list(query, false, limit - out.len(), &page)
                .await?;
            let requests = gmail_ids(&list)
                .into_iter()
                .take(limit - out.len())
                .map(|id| async move { self.gmail_message(&id, "metadata", SEARCH_FIELDS).await });
            let mut messages = stream::iter(requests).buffered(8);
            while let Some(value) = messages.next().await {
                let value = value?;
                out.push(MailMatch {
                    untrusted: true,
                    message: self.gmail_summary(&value)?,
                    snippet: super::line(&text::plain_html(string(&value["snippet"])), 500),
                });
            }
            if out.len() == limit || !super::next_cursor(&mut page, &list["nextPageToken"])? {
                return Ok(out);
            }
        }
    }

    pub(super) async fn gmail_read(&self, id: &str) -> Result<MailMessage> {
        let value = self.gmail_message(id, "full", READ_FIELDS).await?;
        let message = self.gmail_summary(&value)?;
        let mut attachments = Vec::new();
        let body = mime(&value["payload"], &mut attachments);
        Ok(MailMessage {
            untrusted: true,
            message,
            body: super::body(&body),
            attachments,
        })
    }

    pub(super) async fn gmail_brief(&self, since: i64, until: i64) -> Result<Vec<MailNeed>> {
        let mut out = Vec::new();
        let mut page = String::new();
        let query = format!(
            "in:inbox is:unread after:{}",
            since.div_euclid(1000).saturating_sub(1)
        );
        loop {
            let list = self.gmail_list(&query, true, 30, &page).await?;
            let requests = gmail_ids(&list)
                .into_iter()
                .map(|id| async move { self.gmail_message(&id, "metadata", HEADERS).await });
            let mut messages = stream::iter(requests).buffered(8);
            while let Some(value) = messages.next().await {
                let value = value?;
                let labels = array(&value["labelIds"]);
                if !["INBOX", "UNREAD"]
                    .iter()
                    .all(|label| labels.iter().any(|v| v.as_str() == Some(label)))
                {
                    continue;
                }
                let message = self.gmail_summary(&value)?;
                let headers = &value["payload"]["headers"];
                let direct = ["To", "Cc"]
                    .iter()
                    .flat_map(|key| lookup_headers(headers, key))
                    .flat_map(text::addresses)
                    .any(|(_, address)| address.eq_ignore_ascii_case(&self.account.address));
                if direct && super::eligible(&message, headers, since, until) {
                    out.push(message);
                    if out.len() == super::BRIEF_LIMIT {
                        return Ok(out);
                    }
                }
            }
            if !super::next_cursor(&mut page, &list["nextPageToken"])? {
                return Ok(out);
            }
        }
    }

    fn gmail_summary(&self, value: &Value) -> Result<MailNeed> {
        let headers = &value["payload"]["headers"];
        let (name, address) = lookup_headers(headers, "From")
            .next()
            .and_then(|header| text::addresses(header).into_iter().next())
            .unwrap_or_default();
        self.summary(
            string(&value["id"]),
            &name,
            &address,
            &text::decode_header(
                lookup_headers(headers, "Subject")
                    .next()
                    .unwrap_or_default(),
            ),
            value["internalDate"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .or(value["internalDate"].as_i64())
                .context("Gmail reply is missing its received date")?,
        )
    }
}

fn gmail_ids(value: &Value) -> Vec<String> {
    array(&value["messages"])
        .iter()
        .filter_map(|entry| entry["id"].as_str().map(str::to_owned))
        .collect()
}

fn mime(part: &Value, attachments: &mut Vec<String>) -> String {
    let filename = string(&part["filename"]);
    let headers = &part["headers"];
    let disposition = lookup_headers(headers, "Content-Disposition")
        .next()
        .unwrap_or_default();
    if !filename.is_empty()
        || disposition
            .split(';')
            .next()
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("attachment"))
    {
        if !filename.is_empty() && attachments.len() < super::ATTACHMENT_LIMIT {
            attachments.push(super::line(&text::decode_header(filename), 300));
        }
        return String::new();
    }

    let kind = string(&part["mimeType"]);
    if kind.starts_with("multipart/") {
        let mut parts: Vec<_> = array(&part["parts"])
            .iter()
            .map(|child| (string(&child["mimeType"]), mime(child, attachments)))
            .filter(|(_, body)| !body.is_empty())
            .collect();
        return if kind == "multipart/alternative" {
            let preferred = parts.iter().rposition(|(kind, _)| *kind == "text/plain");
            preferred
                .map(|idx| parts.remove(idx))
                .or_else(|| parts.pop())
                .map(|(_, body)| body)
                .unwrap_or_default()
        } else {
            parts
                .into_iter()
                .map(|(_, body)| body)
                .collect::<Vec<_>>()
                .join("\n\n")
        };
    }

    if !matches!(kind, "text/plain" | "text/html") {
        return String::new();
    }
    let data = string(&part["body"]["data"]);
    let Ok(bytes) = URL_SAFE_NO_PAD
        .decode(data)
        .or_else(|_| URL_SAFE.decode(data))
    else {
        return String::new();
    };
    let charset = lookup_headers(headers, "Content-Type")
        .next()
        .and_then(|content_type| {
            content_type.split(';').skip(1).find_map(|parameter| {
                let (key, value) = parameter.trim().split_once('=')?;
                key.trim()
                    .eq_ignore_ascii_case("charset")
                    .then(|| value.trim().trim_matches('"'))
            })
        })
        .unwrap_or("utf-8");
    let value = text::decode(&bytes, charset);
    if kind == "text/html" {
        text::plain_html(&value)
    } else {
        value
    }
}
