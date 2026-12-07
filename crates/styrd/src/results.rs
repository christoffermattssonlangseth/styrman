//! Result packages ("lab notebook"): every file an agent shows (`styr show`) is
//! saved with what produced it, so it can be browsed, compared and approved later.
//!
//! The bytes are stored once per content in `results/<sha[..2]>/<sha256>` in the
//! data folder (unlike `shown/`, they stay when the session is forgotten: a result
//! outlives the chat that made it). The provenance goes in SQLite
//! (`results_store.rs`): the session, agent, Mac and time; the folder's git
//! commit, branch and whether it had uncommitted changes (with a hash of them);
//! the command that made the file and its input files with their hashes, given
//! with `styr show --command/--input` or else read off the session's last shell
//! command that names the file.

use super::Daemon;
use crate::store::results_store::Recorded;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use styr_core::event::{EventKind, ToolKind};
use styr_core::ids::SessionId;
use styr_core::ipc::SessionSummary;
use styr_core::results::{CodeVersion, ResultDetail, ResultInput, ResultSummary, ResultVersion};

/// Inputs bigger than this are listed with their size but not hashed (a show
/// mustn't wait minutes on a dataset).
const MAX_HASH_BYTES: u64 = 512 * 1024 * 1024;
/// At most this many input files per version.
const MAX_INPUTS: usize = 20;
/// How far back in the session to look for the command that made the file.
const LOOKBACK_EVENTS: u64 = 400;

/// What the agent said made the file (`styr show --command/--input`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hints {
    pub command: Option<String>,
    pub inputs: Vec<PathBuf>,
}

pub(crate) fn hash_file(path: &Path) -> Result<(String, u64)> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut n = 0u64;
    loop {
        let k = f.read(&mut buf)?;
        if k == 0 {
            break;
        }
        n += k as u64;
        h.update(&buf[..k]);
    }
    Ok((hex::encode(h.finalize()), n))
}

fn git(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

fn git_line(dir: &Path, args: &[&str]) -> Option<String> {
    let out = git(dir, args)?;
    let s = String::from_utf8_lossy(&out).trim().to_owned();
    (!s.is_empty()).then_some(s)
}

/// The repo `dir` is in (its top folder), if any.
fn repo_root(dir: &Path) -> Option<PathBuf> {
    git_line(dir, &["rev-parse", "--show-toplevel"]).map(PathBuf::from)
}

/// The repo's commit and uncommitted changes, leaving out the result file itself
/// (a new figure would otherwise make every version "uncommitted").
fn code_version(root: &Path, result_rel: Option<&str>) -> Option<CodeVersion> {
    let commit = git_line(root, &["rev-parse", "HEAD"])?;
    let branch = git_line(root, &["rev-parse", "--abbrev-ref", "HEAD"]).filter(|b| b != "HEAD");
    let exclude = result_rel.map(|r| format!(":(exclude,literal){r}"));
    let mut status_args = vec!["status", "--porcelain", "--", "."];
    let mut diff_args = vec!["diff", "HEAD", "--binary", "--", "."];
    if let Some(e) = &exclude {
        status_args.push(e);
        diff_args.push(e);
    }
    let status = git(root, &status_args).unwrap_or_default();
    let dirty = !status.is_empty();
    let diff_sha256 = dirty.then(|| {
        let mut h = Sha256::new();
        h.update(git(root, &diff_args).unwrap_or_default());
        h.update(&status);
        hex::encode(h.finalize())
    });
    Some(CodeVersion {
        commit,
        branch,
        dirty,
        diff_sha256,
    })
}

/// `path` relative to `folder` when inside it, else as is.
fn relative(path: &Path, folder: &Path) -> String {
    path.strip_prefix(folder)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

fn input(path: &Path, folder: &Path) -> ResultInput {
    let shown = relative(path, folder);
    let bytes = std::fs::metadata(path).ok().map(|m| m.len());
    let sha256 = match bytes {
        Some(n) if n <= MAX_HASH_BYTES => hash_file(path).ok().map(|(h, _)| h),
        _ => None,
    };
    ResultInput {
        path: shown,
        sha256,
        bytes,
    }
}

/// The shell command an agent ran, from a tool call's arguments.
fn command_of(input: &serde_json::Value, title: &str) -> String {
    for key in ["command", "cmd", "CommandLine", "commandLine"] {
        match input.get(key) {
            Some(serde_json::Value::String(s)) => return s.clone(),
            Some(serde_json::Value::Array(a)) => {
                let parts: Vec<_> = a.iter().filter_map(|p| p.as_str()).collect();
                if !parts.is_empty() {
                    // Codex sends ["bash", "-lc", "the command"].
                    if parts.len() == 3 && parts[1].starts_with('-') {
                        return parts[2].to_owned();
                    }
                    return parts.join(" ");
                }
            }
            _ => {}
        }
    }
    title.to_owned()
}

/// Files a command names that exist (relative to `cwd`), other than `output`:
/// `python plot.py data/counts.csv` gives plot.py and data/counts.csv.
fn files_in_command(command: &str, cwd: &Path, output: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for raw in command
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&' | '<' | '>' | '(' | ')'))
    {
        let token = raw.trim_matches(|c| c == '"' || c == '\'' || c == '`');
        let token = token.rsplit_once('=').map_or(token, |(k, v)| {
            if k.starts_with('-') || !k.contains('/') {
                v
            } else {
                token
            }
        });
        if token.is_empty() || token.starts_with('-') || token.starts_with('$') {
            continue;
        }
        let p = if Path::new(token).is_absolute() {
            PathBuf::from(token)
        } else {
            cwd.join(token)
        };
        let Ok(p) = p.canonicalize() else { continue };
        if p == output || !p.is_file() || found.contains(&p) {
            continue;
        }
        found.push(p);
        if found.len() == MAX_INPUTS {
            break;
        }
    }
    found
}

impl Daemon {
    fn results_dir(&self) -> Result<PathBuf> {
        Ok(self
            .data_dir_path()
            .context("no data folder")?
            .join("results"))
    }

    fn blob_path(&self, sha256: &str) -> Result<PathBuf> {
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("no such file");
        }
        Ok(self.results_dir()?.join(&sha256[..2]).join(sha256))
    }

    /// The last shell command in the session that names the file (not `styr show`
    /// itself), or the last edit that wrote it.
    fn command_that_made(&self, s: &SessionSummary, path: &Path) -> Option<String> {
        let name = path.file_name()?.to_string_lossy().into_owned();
        let since = s.last_seq.saturating_sub(LOOKBACK_EVENTS);
        let events = self.events(&s.id, since, LOOKBACK_EVENTS as u32).ok()?;
        events.iter().rev().find_map(|e| {
            let EventKind::ToolCall { tool, .. } = &e.kind else {
                return None;
            };
            match tool.kind {
                ToolKind::Execute => {
                    let c = command_of(&tool.input, &tool.title);
                    (c.contains(&name) && !c.contains("styr show")).then_some(c)
                }
                ToolKind::Edit => tool
                    .locations
                    .iter()
                    .any(|l| l == path || l.file_name().is_some_and(|n| n == name.as_str()))
                    .then(|| tool.title.clone()),
                _ => None,
            }
        })
    }

    /// Save a shown file as a version of its result, with its provenance.
    pub(crate) fn record_result(
        &self,
        s: &SessionSummary,
        path: &Path,
        mime: &str,
        caption: Option<String>,
        hints: &Hints,
    ) -> Result<Recorded> {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let cwd = s
            .cwd
            .clone()
            .or_else(|| path.parent().map(Path::to_path_buf))
            .context("no folder")?;
        let cwd = cwd.canonicalize().unwrap_or(cwd);
        let root = repo_root(&cwd).map(|r| r.canonicalize().unwrap_or(r));
        let folder = root.clone().unwrap_or_else(|| cwd.clone());
        let rel = relative(&path, &folder);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());

        // The bytes, once per content.
        let (sha256, bytes) = hash_file(&path)?;
        let blob = self.blob_path(&sha256)?;
        if !blob.exists() {
            let dir = blob.parent().context("no folder")?;
            std::fs::create_dir_all(dir)?;
            let tmp = tempfile::NamedTempFile::new_in(dir)?;
            std::fs::copy(&path, tmp.path())?;
            tmp.persist(&blob).map_err(|e| e.error)?;
        }

        let inside = path.starts_with(&folder).then_some(rel.as_str());
        let code = root.as_deref().and_then(|r| code_version(r, inside));
        let (command, guessed) = match hints.command.clone() {
            Some(c) => (Some(c), false),
            None => {
                let c = self.command_that_made(s, &path);
                let guessed = c.is_some();
                (c, guessed)
            }
        };
        let inputs: Vec<ResultInput> = if !hints.inputs.is_empty() {
            hints
                .inputs
                .iter()
                .take(MAX_INPUTS)
                .map(|p| {
                    let p = if p.is_absolute() {
                        p.clone()
                    } else {
                        cwd.join(p)
                    };
                    input(&p.canonicalize().unwrap_or(p), &folder)
                })
                .collect()
        } else if let Some(c) = &command {
            files_in_command(c, &cwd, &path)
                .iter()
                .map(|p| input(p, &folder))
                .collect()
        } else {
            vec![]
        };
        let guessed =
            guessed || (hints.inputs.is_empty() && !inputs.is_empty() && hints.command.is_none());
        let version = ResultVersion {
            version: 0,
            sha256,
            bytes,
            mime: mime.to_owned(),
            session: s.id.to_string(),
            agent: s.agent.as_str().to_owned(),
            session_title: s.title.clone(),
            machine: Self::host_name(),
            created_ms: styr_core::event::now_ms(),
            caption,
            command,
            guessed,
            inputs,
            code,
        };
        self.lock()
            .store
            .add_result_version(&folder.to_string_lossy(), &rel, &name, &version)
    }

    /// Save bytes styrd made itself (a night run's report) as a version of the
    /// result at `rel` in `folder`. `v` carries the provenance; its sha256, size and
    /// version are filled in here.
    pub(crate) fn record_made_result(
        &self,
        folder: &Path,
        rel: &str,
        bytes: &[u8],
        mut v: ResultVersion,
    ) -> Result<Recorded> {
        let sha256 = hex::encode(Sha256::digest(bytes));
        let blob = self.blob_path(&sha256)?;
        if !blob.exists() {
            let dir = blob.parent().context("no folder")?;
            std::fs::create_dir_all(dir)?;
            let tmp = tempfile::NamedTempFile::new_in(dir)?;
            std::fs::write(tmp.path(), bytes)?;
            tmp.persist(&blob).map_err(|e| e.error)?;
        }
        v.sha256 = sha256;
        v.bytes = bytes.len() as u64;
        let name = Path::new(rel)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        self.lock()
            .store
            .add_result_version(&folder.to_string_lossy(), rel, &name, &v)
    }

    /// Results, newest first, in a folder (or below it) and/or from a session.
    pub fn list_results(
        &self,
        folder: Option<&str>,
        session: Option<&SessionId>,
    ) -> Result<Vec<ResultSummary>> {
        // A folder inside a repo stands for the repo (results are kept per repo).
        let folder = folder.map(|f| {
            let p = Path::new(f);
            let p = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
            repo_root(&p)
                .map(|r| r.canonicalize().unwrap_or(r))
                .unwrap_or(p)
                .to_string_lossy()
                .into_owned()
        });
        self.lock()
            .store
            .results(folder.as_deref(), session.map(SessionId::as_str))
    }

    pub fn result_detail(&self, id: &str) -> Result<ResultDetail> {
        self.lock().store.result(id)?.context("no such result")
    }

    /// The session that made a version (whose owner an approval concerns).
    pub fn result_session(&self, id: &str, version: Option<u32>) -> Result<(u32, SessionId)> {
        let v = self
            .lock()
            .store
            .result_version(id, version)?
            .context("no such result or version")?;
        Ok((v.version, SessionId::from(v.session.as_str())))
    }

    /// `by` approves `version` (the latest if None). Already approved by them: no change.
    pub fn approve_result(
        &self,
        id: &str,
        version: Option<u32>,
        by: &str,
        person_id: Option<&str>,
    ) -> Result<ResultDetail> {
        let (version, _) = self.result_session(id, version)?;
        let now = styr_core::event::now_ms();
        if self
            .lock()
            .store
            .approve_result(id, version, by, person_id, now)?
        {
            tracing::info!(result = id, version, by, "result approved");
        }
        self.result_detail(id)
    }

    /// A paired phone's name (who approved, on a Mac without a team).
    pub fn device_name(&self, device: &str) -> String {
        self.lock()
            .store
            .device(device)
            .ok()
            .flatten()
            .map(|d| d.name)
            .unwrap_or_else(|| "a phone".into())
    }

    /// A version's bytes, type and file name.
    pub fn result_file(&self, id: &str, version: Option<u32>) -> Result<(Vec<u8>, String, String)> {
        let (v, name) = {
            let g = self.lock();
            let v = g
                .store
                .result_version(id, version)?
                .context("no such result or version")?;
            let name = g.store.result(id)?.map(|d| d.name).unwrap_or_default();
            (v, name)
        };
        let bytes = std::fs::read(self.blob_path(&v.sha256)?).context("the saved copy is gone")?;
        Ok((bytes, v.mime, name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use styr_core::event::{EventSource, ToolInfo, ToolStatus};
    use styr_core::ids::{AgentKind, NativeSessionRef, ToolCallId};
    use styr_core::ipc::SessionUpdate;

    fn sh(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    fn run(call: &str, command: &str) -> EventKind {
        EventKind::ToolCall {
            call: ToolCallId::from(call),
            tool: ToolInfo {
                name: "Bash".into(),
                kind: ToolKind::Execute,
                title: format!("Run `{command}`"),
                input: serde_json::json!({ "command": command }),
                locations: vec![],
            },
            status: ToolStatus::Completed,
            output: None,
        }
    }

    #[test]
    fn a_shown_figure_is_kept_with_what_made_it() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        d.reload_push(Some(&data)).ok();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("out")).unwrap();
        std::fs::write(repo.join("plot.py"), "print('plot')").unwrap();
        std::fs::write(repo.join("counts.csv"), "a,b\n1,2\n").unwrap();
        sh(&repo, &["init", "-q", "-b", "main"]);
        sh(&repo, &["add", "."]);
        sh(&repo, &["commit", "-qm", "first"]);

        let native = NativeSessionRef::new(AgentKind::Claude, "n");
        let mut up = SessionUpdate::for_native(native.clone());
        up.cwd = Some(repo.clone());
        d.ingest(&up, EventSource::Daemon, vec![]).unwrap();
        let s = d.set_sharing(&native, true).unwrap();
        d.ingest(
            &up,
            EventSource::Daemon,
            vec![
                run("c1", "python plot.py counts.csv -o out/umap.png"),
                run("c2", "styr show out/umap.png"),
            ],
        )
        .unwrap();
        let fig = repo.join("out/umap.png");
        std::fs::write(&fig, b"\x89PNG one").unwrap();
        d.show_file(&s, &fig, Some("UMAP".into())).unwrap();

        let list = d.list_results(Some(repo.to_str().unwrap()), None).unwrap();
        assert_eq!(list.len(), 1);
        let r = &list[0];
        assert_eq!(
            (r.path.as_str(), r.name.as_str(), r.versions),
            ("out/umap.png", "umap.png", 1)
        );
        let v = &r.latest;
        assert_eq!(v.session, s.to_string());
        assert_eq!(v.agent, "claude");
        assert_eq!(v.caption.as_deref(), Some("UMAP"));
        assert_eq!(
            v.command.as_deref(),
            Some("python plot.py counts.csv -o out/umap.png")
        );
        assert!(v.guessed);
        assert_eq!(
            v.inputs.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(),
            ["plot.py", "counts.csv"]
        );
        assert_eq!(
            v.inputs[1].sha256.as_deref(),
            Some(hash_file(&repo.join("counts.csv")).unwrap().0.as_str())
        );
        let code = v.code.clone().unwrap();
        assert_eq!(code.branch.as_deref(), Some("main"));
        assert!(
            !code.dirty,
            "the new figure itself doesn't count as a change"
        );

        // The original changes: the old version's bytes are still there.
        std::fs::write(repo.join("plot.py"), "print('plot v2')").unwrap();
        std::fs::write(&fig, b"\x89PNG two").unwrap();
        d.show_file_with(
            &s,
            &fig,
            None,
            &Hints {
                command: Some("make figures".into()),
                inputs: vec![PathBuf::from("counts.csv")],
            },
        )
        .unwrap();
        // Shown again unchanged: no new version.
        d.show_file(&s, &fig, None).unwrap();
        let detail = d.result_detail(&r.id).unwrap();
        assert_eq!(detail.versions.len(), 2);
        let v2 = &detail.versions[0];
        assert_eq!(v2.command.as_deref(), Some("make figures"));
        assert!(!v2.guessed);
        assert_eq!(v2.inputs.len(), 1);
        let code2 = v2.code.clone().unwrap();
        assert!(code2.dirty && code2.diff_sha256.is_some());
        assert_eq!(code2.commit, code.commit);

        assert_eq!(d.result_file(&r.id, Some(1)).unwrap().0, b"\x89PNG one");
        let (bytes, mime, name) = d.result_file(&r.id, None).unwrap();
        assert_eq!(
            (bytes.as_slice(), mime.as_str(), name.as_str()),
            (&b"\x89PNG two"[..], "image/png", "umap.png")
        );

        // Kept after the session is forgotten.
        d.forget_session(&s).unwrap();
        assert_eq!(d.result_file(&r.id, Some(1)).unwrap().0, b"\x89PNG one");

        let after = d.approve_result(&r.id, Some(1), "Ada", Some("p1")).unwrap();
        assert_eq!(after.approvals[0].version, 1);
        assert_eq!(after.approvals[0].by, "Ada");
        assert!(d.approve_result(&r.id, Some(7), "Ada", None).is_err());
        assert!(d.result_file("nope", None).is_err());
    }

    #[test]
    fn same_bytes_in_two_results_are_stored_once() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        d.reload_push(Some(&data)).ok();
        let dir = tmp.path().join("plain");
        std::fs::create_dir_all(&dir).unwrap();
        let native = NativeSessionRef::new(AgentKind::Codex, "n");
        let mut up = SessionUpdate::for_native(native.clone());
        up.cwd = Some(dir.clone());
        d.ingest(&up, EventSource::Daemon, vec![]).unwrap();
        let s = d.set_sharing(&native, true).unwrap();
        for n in ["a.pdf", "b.pdf"] {
            std::fs::write(dir.join(n), b"%PDF same").unwrap();
            d.show_file(&s, &dir.join(n), None).unwrap();
        }
        let list = d.list_results(None, Some(&s)).unwrap();
        assert_eq!(list.len(), 2);
        assert!(
            list.iter().all(|r| r.latest.code.is_none()),
            "not a git repo"
        );
        let blobs: Vec<_> = std::fs::read_dir(data.join("results"))
            .unwrap()
            .flatten()
            .flat_map(|d| std::fs::read_dir(d.path()).unwrap().flatten())
            .collect();
        assert_eq!(blobs.len(), 1);
    }

    #[test]
    fn commands_and_their_files() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().canonicalize().unwrap();
        std::fs::write(cwd.join("plot.py"), "").unwrap();
        std::fs::write(cwd.join("in.csv"), "").unwrap();
        std::fs::write(cwd.join("out.png"), "").unwrap();
        let found = files_in_command(
            "cd x && python plot.py --data=in.csv \"in.csv\" > out.png",
            &cwd,
            &cwd.join("out.png"),
        );
        assert_eq!(found, [cwd.join("plot.py"), cwd.join("in.csv")]);
        assert_eq!(
            command_of(
                &serde_json::json!({"command": ["bash", "-lc", "make"]}),
                "t"
            ),
            "make"
        );
        assert_eq!(
            command_of(&serde_json::json!({"CommandLine": "ls"}), "t"),
            "ls"
        );
        assert_eq!(command_of(&serde_json::json!({}), "Run x"), "Run x");
    }
}
