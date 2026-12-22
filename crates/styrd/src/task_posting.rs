//! Owner-issued HTTP task credentials, uploaded folders, and the callback worker.
use super::{Daemon, Record, TaskItem};
use crate::auth::{hash_secret, new_secret, secret_matches};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{StreamExt, stream};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{BufRead, BufReader, ErrorKind, Write},
    os::unix::fs::DirBuilderExt,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use styr_core::{
    deck::DeckLabels,
    event::now_ms,
    ids::RequestId,
    task::{TaskOptions, TaskRoute, TaskSummary, TaskType},
};

pub(crate) const TOKEN_PREFIX: &str = "st1.";
// Three attempts total, starting at closure, after one minute, and nine minutes later.
const RETRY_DELAYS_MS: [i64; 2] = [60_000, 540_000];

pub(crate) struct PostingToken {
    id: String,
    signing_key: [u8; 32],
}

pub(crate) struct PostKey {
    pub key: String,
    pub body_hash: [u8; 32],
}

pub(crate) enum PostOutcome {
    Created(TaskSummary),
    Replayed(TaskSummary),
    Conflict,
}

pub(super) struct NewPosting {
    pub id: String,
    pub posting: Posting,
    pub keyed: bool,
}

fn signing_key(secret: &str) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"Styrman task callback signing key\0");
    hash.update(secret.as_bytes());
    hash.finalize().into()
}

#[derive(Deserialize)]
pub(crate) struct PostTask {
    #[serde(rename = "type")]
    kind: TaskType,
    title: String,
    source: String,
    items: Vec<Value>,
    #[serde(default)]
    files: BTreeMap<String, String>,
    to: Option<String>,
    team: Option<String>,
    due: Option<Due>,
    labels: Option<String>,
    callback_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Due {
    Millis(i64),
    Text(String),
}

impl Due {
    fn millis(self) -> Result<i64> {
        match self {
            Self::Millis(ms) => Ok(ms),
            Self::Text(text) => {
                if let Ok(ms) = text.parse() {
                    return Ok(ms);
                }
                let time = time::OffsetDateTime::parse(
                    &text,
                    &time::format_description::well_known::Rfc3339,
                )
                .context("due time must be RFC3339 (with timezone) or UNIX milliseconds")?;
                Ok(i64::try_from(time.unix_timestamp_nanos() / 1_000_000)?)
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(in crate::daemon) struct Posting {
    pub(in crate::daemon) token_id: String,
    callback: Option<Callback>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Callback {
    url: String,
    signing_key: [u8; 32],
    delivery: Delivery,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Delivery {
    Pending { attempts: usize, next_ms: i64 },
    InFlight,
    Delivered,
    Failed,
}

impl Posting {
    pub(super) fn has_pending_callback(&self) -> bool {
        self.callback
            .as_ref()
            .is_some_and(|c| matches!(c.delivery, Delivery::Pending { .. } | Delivery::InFlight))
    }
}

#[derive(Serialize)]
pub(crate) struct PostedTask {
    #[serde(flatten)]
    summary: TaskSummary,
    answers: Vec<Value>,
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(bytes)?;
    Ok(())
}

const MAX_UPLOAD_FILES: usize = 256;
const MAX_UPLOAD_PATH: usize = 512;

fn write_uploads(folder: &Path, files: BTreeMap<String, String>) -> Result<()> {
    ensure!(
        files.len() <= MAX_UPLOAD_FILES,
        "at most {MAX_UPLOAD_FILES} files per task"
    );
    for (name, data) in files {
        ensure!(
            name.len() <= MAX_UPLOAD_PATH,
            "upload path longer than {MAX_UPLOAD_PATH} bytes: {name}"
        );
        let path = Path::new(&name);
        let mut components = path.components();
        let Some(Component::Normal(first)) = components.next() else {
            anyhow::bail!("invalid upload path: {name}");
        };
        ensure!(
            name.split('/').all(|c| !matches!(c, "" | "." | ".."))
                && !["items.json", "task.json", "deck.json", "answers.jsonl"]
                    .iter()
                    .any(|reserved| first.eq_ignore_ascii_case(reserved)),
            "invalid or reserved upload path: {name}"
        );
        let data = STANDARD
            .decode(data)
            .with_context(|| format!("invalid base64 for {name}"))?;
        let path = folder.join(path);
        fs::create_dir_all(path.parent().unwrap())?;
        write_new(&path, &data).with_context(|| format!("could not write upload {name}"))?;
    }
    Ok(())
}

fn answer_log(folder: &Path) -> Result<Vec<Value>> {
    let file = match File::open(folder.join("answers.jsonl")) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut answers = Vec::new();
    for line in BufReader::new(file).lines() {
        if let Ok(Value::Object(answer)) = serde_json::from_str::<Value>(&line?) {
            answers.push(Value::Object(answer));
        }
    }
    Ok(answers)
}

impl Daemon {
    pub(in crate::daemon) fn create_task_token(&self, name: &str) -> Result<(String, String)> {
        ensure!(
            !name.trim().is_empty() && name.len() <= 128 && !name.chars().any(char::is_control),
            "task token needs a name of 1–128 bytes without control characters"
        );
        let secret = new_secret();
        let id = RequestId::generate().to_string();
        self.lock()
            .store
            .add_task_token(&id, name, &hash_secret(&secret))?;
        Ok((
            format!("{TOKEN_PREFIX}{id}.{secret}"),
            hex::encode(signing_key(&secret)),
        ))
    }

    pub(crate) fn authenticate_task_token(&self, token: &str) -> Result<Option<PostingToken>> {
        let Some((id, secret)) = token
            .strip_prefix(TOKEN_PREFIX)
            .and_then(|t| t.split_once('.'))
        else {
            return Ok(None);
        };
        if id.len() != 26 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) || secret.len() != 43 {
            return Ok(None);
        }
        let hash = self.lock().store.task_token_hash(id)?;
        Ok(hash
            .filter(|h| secret_matches(secret, h))
            .map(|_| PostingToken {
                id: id.into(),
                signing_key: signing_key(secret),
            }))
    }

    fn posted_tasks_dir(&self) -> Result<PathBuf> {
        Ok(self
            .data_dir_path()
            .context("the daemon has no data folder yet")?
            .join("posted-tasks"))
    }

    pub(super) fn remove_posted_folder(&self, id: &str) -> Result<()> {
        match fs::remove_dir_all(self.posted_tasks_dir()?.join(id)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn post_task(
        self: &Arc<Self>,
        token: PostingToken,
        task: PostTask,
        key: Option<PostKey>,
    ) -> Result<PostOutcome> {
        let id = RequestId::generate().to_string();
        let Some(key) = key else {
            return self
                .create_posted_task(token, task, id, false)
                .map(PostOutcome::Created);
        };
        // Keep the reservation, upload and publication together for concurrent
        // retries. Task creation still takes the ordinary task operation lock.
        let _posting = self.tasks.post_retries.lock().unwrap();
        let retry = self.lock().store.reserve_task_post(
            &token.id,
            &key.key,
            &key.body_hash,
            &id,
            now_ms(),
        )?;
        if retry.body_hash.as_slice() != key.body_hash {
            return Ok(PostOutcome::Conflict);
        }
        let id = retry.task_id;
        let record = self.decks_dir()?.join(format!("{id}.json"));
        // The atomic record rename commits the post. A saved response without
        // that record belongs to an interrupted upload and can be rebuilt.
        if record.try_exists()? {
            let response = retry.response.context("missing response for posted task")?;
            return Ok(PostOutcome::Replayed(serde_json::from_str(&response)?));
        }
        self.remove_posted_folder(&id)?;
        let result = self.create_posted_task(token, task, id.clone(), true);
        if result.is_err() && matches!(record.try_exists(), Ok(false)) {
            self.lock().store.discard_task_post_reservation(&id)?;
        }
        result.map(PostOutcome::Created)
    }

    fn create_posted_task(
        self: &Arc<Self>,
        token: PostingToken,
        task: PostTask,
        id: String,
        keyed: bool,
    ) -> Result<TaskSummary> {
        let PostTask {
            kind,
            title,
            source,
            items,
            files,
            to,
            team,
            due,
            labels,
            callback_url,
        } = task;
        ensure!(to.is_none() || team.is_none(), "choose either to or team");
        ensure!(
            labels.is_none() || kind == TaskType::Swipe,
            "labels only apply to swipe"
        );
        let labels = DeckLabels::parse(labels.as_deref().unwrap_or("right=yes,left=no,up=skip"))
            .map_err(anyhow::Error::msg)?;
        let route = match (to, team) {
            (Some(person), _) => TaskRoute::Person(person),
            (_, Some(workspace)) => TaskRoute::Team(workspace),
            _ => TaskRoute::Me,
        };
        let options = TaskOptions {
            kind,
            route,
            due_ms: due.map(Due::millis).transpose()?,
            notify: None,
            replaces: None,
        };
        let callback = callback_url
            .map(|url| -> Result<_> {
                let url = reqwest::Url::parse(&url).context("invalid callback_url")?;
                ensure!(
                    matches!(url.scheme(), "http" | "https")
                        && url.host().is_some()
                        && url.username().is_empty()
                        && url.password().is_none(),
                    "callback_url must be an HTTP or HTTPS URL without user info"
                );
                Ok(Callback {
                    url: url.into(),
                    signing_key: token.signing_key,
                    delivery: Delivery::Pending {
                        attempts: 0,
                        next_ms: 0,
                    },
                })
            })
            .transpose()?;

        let root = self.posted_tasks_dir()?;
        let folder = root.join(&id);
        let record = self.decks_dir()?.join(format!("{id}.json"));
        DirBuilder::new().mode(0o700).recursive(true).create(root)?;
        DirBuilder::new().mode(0o700).create(&folder)?;
        let result = (|| {
            write_new(
                &folder.join("task.json"),
                &serde_json::to_vec(&json!({"title": title, "source": source}))?,
            )?;
            write_new(&folder.join("items.json"), &serde_json::to_vec(&items)?)?;
            // Reserve the answer log during upload, including filesystem-specific
            // aliases for its name. The ordinary task writer creates the log.
            let answers_path = folder.join("answers.jsonl");
            write_new(&answers_path, b"")?;
            write_uploads(&folder, files)?;
            fs::remove_file(answers_path)?;
            let posting = Posting {
                token_id: token.id,
                callback,
            };
            self.create_task_with_posting(
                &folder,
                options,
                labels,
                None,
                Some(NewPosting {
                    id: id.clone(),
                    posting,
                    keyed,
                }),
            )
        })();
        if result.is_err()
            && matches!(record.try_exists(), Ok(false))
            && let Err(error) = self.remove_posted_folder(&id)
        {
            tracing::warn!(task = %id, %error, "could not remove incomplete task upload");
        }
        result
    }

    pub(crate) fn posted_task(
        &self,
        token: &PostingToken,
        id: &str,
        cancel: bool,
    ) -> Result<Option<PostedTask>> {
        let _operation = self.tasks.operation.lock().unwrap();
        let Ok(mut r) = self.task_record(id) else {
            return Ok(None);
        };
        if !r.posting.as_ref().is_some_and(|p| p.token_id == token.id) {
            return Ok(None);
        }
        let count = self.task_count(&r, true);
        self.close_observed(&mut r, count)?;
        if cancel && r.closed_state.is_none() {
            self.cancel_task_record(&mut r)?;
        }
        let summary = r.summary_with_count(&self.lock().store, count)?;
        Ok(Some(PostedTask {
            summary,
            answers: answer_log(&r.folder)?,
        }))
    }

    /// The API has not started yet, so uploads with no task record are crash
    /// leftovers. Recover closed state if a crash happened after an answer append.
    pub(crate) fn recover_posted_tasks(&self) -> Result<()> {
        let root = self.posted_tasks_dir()?;
        let folders = match fs::read_dir(root) {
            Ok(folders) => folders,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let records = self.decks_dir()?;
        for entry in folders {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name.to_str().filter(|s| s.parse::<ulid::Ulid>().is_ok()) else {
                continue;
            };
            if !entry.file_type()?.is_dir() {
                continue;
            }
            if !records.join(format!("{id}.json")).try_exists()? {
                if let Err(error) = self.remove_posted_folder(id) {
                    tracing::warn!(task = %id, %error, "could not remove incomplete task upload");
                }
            } else if let Ok(mut r) = self.task_record(id)
                && r.posting
                    .as_ref()
                    .is_some_and(Posting::has_pending_callback)
                && r.closed_state.is_none()
            {
                let count = self.task_count(&r, false);
                if let Err(error) = self.close_observed(&mut r, count) {
                    tracing::warn!(task = %id, %error, "could not recover task state");
                }
            }
        }
        Ok(())
    }

    fn callback_candidates(&self) -> Result<(Vec<String>, Option<i64>)> {
        let now = now_ms();
        let mut ready = Vec::new();
        let mut next = None;
        for r in self.task_records()? {
            if r.closed_state.is_none() {
                continue;
            }
            if let Some(callback) = r.posting.and_then(|p| p.callback) {
                match callback.delivery {
                    Delivery::Pending { next_ms, .. } if next_ms > now => {
                        next = next.into_iter().chain([next_ms]).min();
                    }
                    Delivery::Pending { .. } | Delivery::InFlight => ready.push(r.id),
                    Delivery::Delivered | Delivery::Failed => {}
                }
            }
        }
        Ok((ready, next))
    }

    fn reserve_callback(&self, id: &str) -> Result<Option<(Record<TaskItem>, usize)>> {
        let _operation = self.tasks.operation.lock().unwrap();
        let mut r = self.task_record(id)?;
        let Some(posting) = r.posting.as_mut() else {
            return Ok(None);
        };
        // Revoking deletes the token row (ids are never reused), so a missing
        // token means its callbacks must stop, including pending retries.
        let revoked = self
            .lock()
            .store
            .task_token_hash(&posting.token_id)?
            .is_none();
        let Some(callback) = posting.callback.as_mut() else {
            return Ok(None);
        };
        if revoked {
            if !matches!(callback.delivery, Delivery::Delivered | Delivery::Failed) {
                callback.delivery = Delivery::Failed;
                self.save_deck(&r)?;
                tracing::info!(task = %id, "task callback skipped: its posting token was revoked");
            }
            return Ok(None);
        }
        let attempts = match callback.delivery {
            Delivery::Pending { attempts, .. } => attempts,
            Delivery::InFlight => {
                // A restart cannot know if the receiver accepted this attempt.
                // Preserve at-most-once dispatch for an interrupted attempt.
                callback.delivery = Delivery::Failed;
                self.save_deck(&r)?;
                tracing::warn!(task = %id, "task callback interrupted before its outcome was recorded");
                return Ok(None);
            }
            Delivery::Delivered | Delivery::Failed => return Ok(None),
        };
        callback.delivery = Delivery::InFlight;
        self.save_deck(&r)?;
        Ok(Some((r, attempts)))
    }

    fn finish_callback(&self, id: &str, delivery: Delivery) -> Result<()> {
        let _operation = self.tasks.operation.lock().unwrap();
        let mut r = self.task_record(id)?;
        let callback = r
            .posting
            .as_mut()
            .and_then(|p| p.callback.as_mut())
            .context("no task callback")?;
        callback.delivery = delivery;
        self.save_deck(&r)
    }

    async fn deliver_task_callback(
        self: &Arc<Self>,
        client: &reqwest::Client,
        id: String,
    ) -> Result<()> {
        let daemon = self.clone();
        let (r, attempts) =
            match tokio::task::spawn_blocking(move || daemon.reserve_callback(&id)).await?? {
                Some(reserved) => reserved,
                None => return Ok(()),
            };
        let id = r.id.clone();
        let request = tokio::task::spawn_blocking(move || -> Result<_> {
            let callback = r
                .posting
                .and_then(|p| p.callback)
                .context("no task callback")?;
            let answers = answer_log(&r.folder)?;
            let body = serde_json::to_vec(&json!({
                "id": r.id, "state": r.closed_state, "title": r.title, "answers": answers,
                "sent_ms": now_ms(),
            }))?;
            let mut mac =
                Hmac::<Sha256>::new_from_slice(&callback.signing_key).expect("valid HMAC key");
            mac.update(&body);
            let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
            Ok((callback.url, signature, body))
        })
        .await?;
        let delivered = match request {
            Ok((url, signature, body)) => client
                .post(url)
                .header("Content-Type", "application/json")
                .header("X-Styrman-Signature", signature)
                .body(body)
                .send()
                .await
                .is_ok_and(|r| r.status().is_success()),
            Err(error) => {
                tracing::warn!(task = %id, %error, "could not prepare task callback");
                false
            }
        };
        let delivery = if delivered {
            Delivery::Delivered
        } else if let Some(delay) = RETRY_DELAYS_MS.get(attempts) {
            Delivery::Pending {
                attempts: attempts + 1,
                next_ms: now_ms() + delay,
            }
        } else {
            tracing::warn!(task = %id, "task callback delivery failed");
            Delivery::Failed
        };
        let daemon = self.clone();
        tokio::task::spawn_blocking(move || daemon.finish_callback(&id, delivery)).await?
    }

    pub(crate) async fn run_task_callbacks(
        self: Arc<Self>,
        mut stop: tokio::sync::watch::Receiver<bool>,
    ) {
        let client = match reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                tracing::warn!(%error, "could not initialize task callbacks");
                return;
            }
        };
        while !*stop.borrow() {
            let daemon = self.clone();
            let scan = tokio::task::spawn_blocking(move || daemon.callback_candidates()).await;
            let delay = match scan {
                Ok(Ok((ready, next))) => {
                    if !ready.is_empty() {
                        let ok = stream::iter(ready)
                            .map(|id| async {
                                if *stop.borrow() {
                                    return true;
                                }
                                if let Err(error) = self.deliver_task_callback(&client, id).await {
                                    tracing::warn!(%error, "could not process task callback");
                                    return false;
                                }
                                true
                            })
                            .buffer_unordered(8)
                            .fold(true, |ok, result| async move { ok && result })
                            .await;
                        if ok {
                            continue;
                        }
                        Some(Duration::from_secs(30))
                    } else {
                        next.map(|ms| {
                            Duration::from_millis(ms.saturating_sub(now_ms()).max(0) as u64)
                        })
                    }
                }
                Ok(Err(error)) => {
                    tracing::warn!(%error, "could not scan task callbacks");
                    Some(Duration::from_secs(30))
                }
                Err(error) => {
                    tracing::warn!(%error, "task callback scan failed");
                    Some(Duration::from_secs(30))
                }
            };
            tokio::select! {
                _ = stop.wait_for(|v| *v) => return,
                _ = self.tasks.callbacks_changed.notified() => {},
                _ = async {
                    if let Some(delay) = delay {
                        tokio::time::sleep(delay).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {},
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use styr_core::deck::DeckState;

    #[test]
    fn posted_folder_and_record_are_pruned_after_callback_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.reload_push(Some(dir.path())).unwrap();

        let (token, _) = d.create_task_token("poster").unwrap();
        let credentials = || d.authenticate_task_token(&token).unwrap().unwrap();
        let mut spec = json!({
            "type": "approve", "title": "Review", "source": "Poster",
            "items": [{"id":"one","file":"assets/review.txt"}],
            "files": {"assets/review.txt":STANDARD.encode("review me")},
            "callback_url": "http://localhost/closed",
        });
        spec["files"]["../../outside"] = json!(STANDARD.encode("unsafe"));
        assert!(
            d.post_task(
                credentials(),
                serde_json::from_value(spec.clone()).unwrap(),
                None
            )
            .is_err()
        );
        assert_eq!(
            fs::read_dir(d.posted_tasks_dir().unwrap()).unwrap().count(),
            0
        );
        spec["files"]
            .as_object_mut()
            .unwrap()
            .remove("../../outside");

        let PostOutcome::Created(summary) = d
            .post_task(credentials(), serde_json::from_value(spec).unwrap(), None)
            .unwrap()
        else {
            panic!("expected a new task")
        };
        let folder = d.posted_tasks_dir().unwrap().join(&summary.id);
        assert_eq!(
            fs::read(folder.join("assets/review.txt")).unwrap(),
            b"review me"
        );
        let closed = d
            .posted_task(&credentials(), &summary.id, true)
            .unwrap()
            .unwrap();
        assert_eq!(closed.summary.state, DeckState::Cancelled);
        assert!(closed.answers.is_empty());

        let r = d.task_record(&summary.id).unwrap();
        let cutoff = r.closed_ms.unwrap() + super::super::RETAIN_MS;
        d.prune_tasks(cutoff);
        assert!(folder.is_dir());
        assert_eq!(d.callback_candidates().unwrap().0, [summary.id.clone()]);
        assert!(d.reserve_callback(&summary.id).unwrap().is_some());
        d.finish_callback(&summary.id, Delivery::Delivered).unwrap();
        assert!(d.callback_candidates().unwrap().0.is_empty());
        d.prune_tasks(cutoff - 1);
        assert!(folder.is_dir());
        d.prune_tasks(cutoff);
        assert!(!folder.exists());
        assert!(d.task_record(&summary.id).is_err());
    }

    #[test]
    fn revoked_token_stops_pending_callbacks() {
        let dir = tempfile::tempdir().unwrap();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.reload_push(Some(dir.path())).unwrap();

        let (token, _) = d.create_task_token("poster").unwrap();
        let credentials = || d.authenticate_task_token(&token).unwrap().unwrap();
        let spec = json!({
            "type": "approve", "title": "Review", "source": "Poster",
            "items": [{"id":"one","file":"review.txt"}],
            "files": {"review.txt":STANDARD.encode("review me")},
            "callback_url": "http://localhost/closed",
        });
        let PostOutcome::Created(summary) = d
            .post_task(credentials(), serde_json::from_value(spec).unwrap(), None)
            .unwrap()
        else {
            panic!("expected a new task")
        };
        d.posted_task(&credentials(), &summary.id, true)
            .unwrap()
            .unwrap();
        assert_eq!(d.callback_candidates().unwrap().0, [summary.id.clone()]);

        d.lock().store.revoke_task_token("poster").unwrap();
        assert!(d.reserve_callback(&summary.id).unwrap().is_none());
        assert!(d.callback_candidates().unwrap().0.is_empty());
    }
}
