use super::{Mailbox, array, string, text};
use anyhow::{Context, Result, ensure};
use reqwest::Url;
use serde_json::Value;
use styr_core::mail::{MailMatch, MailMessage, MailNeed};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const SUMMARY_FIELDS: &str = "id,from,subject,receivedDateTime";
const SEARCH_FIELDS: &str = "id,from,subject,receivedDateTime,bodyPreview";
const BRIEF_FIELDS: &str = "id,from,subject,receivedDateTime,isRead,inferenceClassification,toRecipients,ccRecipients,internetMessageHeaders";

impl Mailbox<'_> {
    pub(super) async fn graph_search(&self, query: &str, limit: usize) -> Result<Vec<MailMatch>> {
        let mut url = self.url(&["me", "messages"])?;
        let search = format!("\"{}\"", query.replace('\\', "\\\\").replace('"', "\\\""));
        url.query_pairs_mut().extend_pairs([
            ("$search", search.as_str()),
            ("$select", SEARCH_FIELDS),
            ("$top", &limit.to_string()),
        ]);
        let original = url.clone();
        let mut out = Vec::new();
        loop {
            let page = self.get(url.clone()).await?;
            for value in array(&page["value"]).iter().take(limit - out.len()) {
                out.push(MailMatch {
                    untrusted: true,
                    message: self.graph_summary(value)?,
                    snippet: super::line(string(&value["bodyPreview"]), 500),
                });
            }
            if out.len() == limit || !next_page(&original, &mut url, &page)? {
                return Ok(out);
            }
        }
    }

    pub(super) async fn graph_read(&self, id: &str) -> Result<MailMessage> {
        let mut url = self.url(&["me", "messages", id])?;
        url.query_pairs_mut()
            .append_pair("$select", &format!("{SUMMARY_FIELDS},body"));
        let value = self.get(url).await?;
        let content = string(&value["body"]["content"]);
        let html;
        let body = if string(&value["body"]["contentType"]).eq_ignore_ascii_case("html") {
            html = text::plain_html(content);
            &html
        } else {
            content
        };
        let message = self.graph_summary(&value)?;

        // hasAttachments excludes inline attachments. Request only names even
        // when that flag is false, and never fetch an attachment by its ID.
        let mut url = self.url(&["me", "messages", id, "attachments"])?;
        url.query_pairs_mut().append_pair("$select", "name");
        let original = url.clone();
        let mut attachments = Vec::new();
        loop {
            let page = self.get(url.clone()).await?;
            for entry in array(&page["value"])
                .iter()
                .take(super::ATTACHMENT_LIMIT - attachments.len())
            {
                if let Some(name) = entry["name"].as_str() {
                    attachments.push(super::line(name, 300));
                }
            }
            if attachments.len() == super::ATTACHMENT_LIMIT
                || !next_page(&original, &mut url, &page)?
            {
                break;
            }
        }
        Ok(MailMessage {
            untrusted: true,
            message,
            body: super::body(body),
            attachments,
        })
    }

    pub(super) async fn graph_brief(&self, since: i64, until: i64) -> Result<Vec<MailNeed>> {
        let timestamp = |ms| -> Result<String> {
            Ok(
                OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)?
                    .format(&Rfc3339)?,
            )
        };
        let filter = format!(
            "receivedDateTime ge {} and receivedDateTime le {} and isRead eq false and inferenceClassification eq 'focused'",
            timestamp(since)?,
            timestamp(until)?
        );
        let mut url = self.url(&["me", "mailFolders", "inbox", "messages"])?;
        url.query_pairs_mut().extend_pairs([
            ("$filter", filter.as_str()),
            ("$orderby", "receivedDateTime desc"),
            ("$select", BRIEF_FIELDS),
            ("$top", "30"),
        ]);
        let original = url.clone();
        let mut out = Vec::new();
        loop {
            let page = self.get(url.clone()).await?;
            for value in array(&page["value"]) {
                if value["isRead"].as_bool() != Some(false)
                    || value["inferenceClassification"] != "focused"
                {
                    continue;
                }
                let direct = array(&value["toRecipients"])
                    .iter()
                    .chain(array(&value["ccRecipients"]))
                    .any(|r| {
                        string(&r["emailAddress"]["address"])
                            .eq_ignore_ascii_case(&self.account.address)
                    });
                if direct {
                    let message = self.graph_summary(value)?;
                    if super::eligible(&message, &value["internetMessageHeaders"], since, until) {
                        out.push(message);
                        if out.len() == super::BRIEF_LIMIT {
                            return Ok(out);
                        }
                    }
                }
            }
            if !next_page(&original, &mut url, &page)? {
                return Ok(out);
            }
        }
    }

    fn graph_summary(&self, value: &Value) -> Result<MailNeed> {
        let from = &value["from"]["emailAddress"];
        let date = OffsetDateTime::parse(string(&value["receivedDateTime"]), &Rfc3339)
            .context("Outlook reply is missing a valid received date")?;
        self.summary(
            string(&value["id"]),
            string(&from["name"]),
            string(&from["address"]),
            string(&value["subject"]),
            (date.unix_timestamp_nanos() / 1_000_000) as i64,
        )
    }
}

fn next_page(original: &Url, url: &mut Url, page: &Value) -> Result<bool> {
    let Some(next) = page["@odata.nextLink"].as_str() else {
        return Ok(false);
    };
    let next = original
        .join(next)
        .map_err(|_| anyhow::anyhow!("invalid Outlook page link"))?;
    ensure!(
        next.origin() == original.origin()
            && next.path() == original.path()
            && next.username().is_empty()
            && next.password().is_none()
            && next != *url,
        "unexpected Outlook page link"
    );
    *url = next;
    Ok(true)
}
