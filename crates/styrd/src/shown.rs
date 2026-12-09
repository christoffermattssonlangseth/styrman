//! Files an agent shows you (`styr show <file>`): a figure, a screenshot, a PDF.
//!
//! styrd copies the file into its data folder, `shown/<session>/`, so the phone
//! still sees it after the agent overwrites or deletes the original, and adds a
//! `file_shared` event to the session. The phone fetches the copy with
//! `GET /v1/file/{session}/{file}` (device token). Shared sessions only; the copies
//! go when the session is forgotten.

use crate::daemon::Daemon;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use styr_core::event::{EventKind, EventSource};
use styr_core::ids::SessionId;
use styr_core::ipc::SessionUpdate;

/// Largest file shown (a phone has to download it).
pub const MAX_BYTES: u64 = 25 * 1024 * 1024;

/// What a file is, by its extension: only kinds a phone can show.
pub fn mime_of(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "tif" | "tiff" => "image/tiff",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        // Documents and data an agent makes, for Quick Look on the phone.
        "txt" | "log" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "rtf" => "application/rtf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "doc" => "application/msword",
        "xls" => "application/vnd.ms-excel",
        "ppt" => "application/vnd.ms-powerpoint",
        "key" => "application/vnd.apple.keynote",
        "pages" => "application/vnd.apple.pages",
        "numbers" => "application/vnd.apple.numbers",
        "epub" => "application/epub+zip",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        _ => return None,
    })
}

fn folder(data_dir: &Path, session: &SessionId) -> PathBuf {
    data_dir
        .join("shown")
        .join(crate::uploads::safe_name(session.as_str()))
}

impl Daemon {
    /// Show `path` on the phone in `session` (shared). Returns the copy's name.
    pub fn show_file(
        &self,
        session: &SessionId,
        path: &Path,
        caption: Option<String>,
    ) -> Result<String> {
        self.show_file_with(session, path, caption, &Default::default())
    }

    /// `show_file`, with what the agent said made the file (kept with the result).
    pub fn show_file_with(
        &self,
        session: &SessionId,
        path: &Path,
        caption: Option<String>,
        hints: &crate::daemon::results::Hints,
    ) -> Result<String> {
        let Some(s) = self.summary(session)?.filter(|s| s.shared) else {
            bail!("this session isn't shared with the phone; type /styr in it first");
        };
        let mime = mime_of(path).with_context(|| {
            format!(
                "{} isn't a kind the phone can show (images, pdf, text, markdown, csv, json, html, Office and iWork documents, epub, audio, video)",
                path.display()
            )
        })?;
        let meta =
            std::fs::metadata(path).with_context(|| format!("can't read {}", path.display()))?;
        if !meta.is_file() {
            bail!("{} isn't a file", path.display());
        }
        if meta.len() == 0 {
            bail!("{} is empty", path.display());
        }
        if meta.len() > MAX_BYTES {
            bail!(
                "{} is {} MB; the phone takes at most {} MB",
                path.display(),
                meta.len() / 1_000_000,
                MAX_BYTES / 1_000_000
            );
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let dir = folder(&self.data_dir_path().context("no data folder")?, session);
        std::fs::create_dir_all(&dir)?;
        let tag: [u8; 6] = rand::random();
        let tag: String = tag.iter().map(|b| format!("{b:02x}")).collect();
        let file = format!("{tag}-{}", crate::uploads::safe_name(&name));
        std::fs::copy(path, dir.join(&file))
            .with_context(|| format!("couldn't copy {}", path.display()))?;
        let caption = caption
            .map(|c| c.trim().to_owned())
            .filter(|c| !c.is_empty());
        // Kept as a result with its provenance (the lab notebook). Never stops the show.
        if let Err(e) = self.record_result(&s, path, mime, caption.clone(), hints) {
            tracing::warn!(path = %path.display(), "couldn't save the result: {e:#}");
        }
        let native = styr_core::ids::NativeSessionRef::new(s.agent, s.native_id.clone());
        self.ingest(
            &SessionUpdate::for_native(native),
            EventSource::Daemon,
            vec![EventKind::FileShared {
                file: file.clone(),
                name,
                mime: mime.into(),
                bytes: meta.len(),
                caption,
            }],
        )?;
        Ok(file)
    }

    /// A shown file's bytes and type, for the phone.
    pub fn shown_file(&self, session: &SessionId, file: &str) -> Result<(Vec<u8>, &'static str)> {
        if file.is_empty() || crate::uploads::safe_name(file) != file || file.contains("..") {
            bail!("no such file");
        }
        if !self.summary(session)?.is_some_and(|s| s.shared) {
            bail!("no such file");
        }
        let path = folder(&self.data_dir_path().context("no data folder")?, session).join(file);
        let mime = mime_of(&path).unwrap_or("application/octet-stream");
        let bytes = std::fs::read(&path).context("no such file")?;
        Ok((bytes, mime))
    }

    /// A file the session mentions or changed (a PDF, image or document), for the phone
    /// to open: `path` as written, relative to the session's folder or absolute. A
    /// bare name not found there is looked for in its subfolders (agents often name
    /// just the file). Not there: the folders of the other shared sessions, newest
    /// first (a file one agent made is often talked about in another session); the
    /// phone already sees those. Only kinds the phone can show, only inside them.
    pub fn mentioned_file(
        &self,
        session: &SessionId,
        path: &str,
    ) -> Result<(Vec<u8>, &'static str, String)> {
        self.mentioned_file_for(session, path, None)
    }

    /// As `mentioned_file`; with `browser` (the asking person, as the file browser
    /// knows them), a full or `~/` path outside the sessions' folders is opened
    /// when the file browser would open it (home or workspaces, never secrets).
    pub fn mentioned_file_for(
        &self,
        session: &SessionId,
        path: &str,
        browser: Option<Option<&crate::policy::Person>>,
    ) -> Result<(Vec<u8>, &'static str, String)> {
        let s = self
            .summary(session)?
            .filter(|s| s.shared)
            .context("no such session")?;
        let path = path.trim().trim_start_matches("./");
        let mime = mime_of(Path::new(path)).context("not a kind of file the phone can open")?;
        let own = s.cwd.clone().context("this session has no folder")?;
        let mut roots = vec![own.clone()];
        for p in self.peers(Some(&s.id))? {
            if let Some(c) = p.cwd
                && !roots.contains(&c)
            {
                roots.push(c);
            }
        }
        let in_roots = roots
            .iter()
            .filter_map(|r| r.canonicalize().ok())
            .find_map(|root| find_in(&root, path));
        let found = in_roots
            .or_else(|| {
                let person = browser?;
                if !(path.starts_with('/') || path.starts_with("~/")) {
                    return None;
                }
                let scope = self.file_scope(person).ok()?;
                crate::files::resolve(&scope, path).ok()
            })
            .with_context(|| {
                let here = own
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                format!("it isn't in {here} or the other shared sessions' folders")
            })?;
        let meta = std::fs::metadata(&found).context("not found")?;
        if !meta.is_file() {
            bail!("not a file");
        }
        if meta.len() > MAX_BYTES {
            bail!("too big to open on the phone");
        }
        let name = found
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        Ok((std::fs::read(&found)?, mime, name))
    }

    /// Remove a forgotten session's shown files.
    pub fn forget_shown(&self, session: &SessionId) {
        if let Some(d) = self.data_dir_path() {
            let _ = std::fs::remove_dir_all(folder(&d, session));
        }
    }
}

/// `path` inside the (canonical) folder `root`, or a bare name a few levels down;
/// never anything outside it (symlinks resolved).
fn find_in(root: &Path, path: &str) -> Option<PathBuf> {
    let wanted = match path.strip_prefix("~/") {
        Some(rest) => dirs_home()?.join(rest),
        None => root.join(path),
    };
    let found = match wanted.canonicalize() {
        Ok(p) => p,
        Err(_) if !path.contains('/') => find_below(root, path)?,
        Err(_) => return None,
    };
    found.starts_with(root).then_some(found)
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// The newest file called `name` a few levels below `root`, skipping hidden folders
/// and build output; gives up after a few thousand entries.
fn find_below(root: &Path, name: &str) -> Option<PathBuf> {
    const SKIP: [&str; 5] = ["node_modules", "target", "build", "DerivedData", "venv"];
    let mut todo = vec![(root.to_path_buf(), 0)];
    let mut seen = 0;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    while let Some((dir, depth)) = todo.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            seen += 1;
            if seen > 5000 {
                return best.map(|(_, p)| p);
            }
            let n = e.file_name();
            let n = n.to_string_lossy();
            let Ok(kind) = e.file_type() else { continue };
            if kind.is_dir() {
                if depth < 4 && !n.starts_with('.') && !SKIP.contains(&n.as_ref()) {
                    todo.push((e.path(), depth + 1));
                }
            } else if n == name {
                let at = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                if best.as_ref().is_none_or(|(t, _)| at > *t) {
                    best = Some((at, e.path()));
                }
            }
        }
    }
    best.and_then(|(_, p)| p.canonicalize().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shown_figure_reaches_the_phone_and_survives_the_original() {
        use crate::store::Store;
        use styr_core::ids::{AgentKind, NativeSessionRef};
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let _ = d.reload_push(Some(tmp.path()));
        let native = NativeSessionRef::new(AgentKind::Claude, "n");
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        let fig = tmp.path().join("umap.png");
        std::fs::write(&fig, b"\x89PNG fake").unwrap();
        let other = tmp.path().join("build.rs");
        std::fs::write(&other, b"a,b").unwrap();

        let s = d.set_sharing(&native, false).unwrap();
        assert!(d.show_file(&s, &fig, None).is_err(), "not shared");
        d.set_sharing(&native, true).unwrap();
        assert!(
            d.show_file(&s, &other, None).is_err(),
            "not a kind the phone opens"
        );

        let file = d.show_file(&s, &fig, Some(" UMAP ".into())).unwrap();
        std::fs::remove_file(&fig).unwrap();
        let (bytes, mime) = d.shown_file(&s, &file).unwrap();
        assert_eq!(
            (bytes.as_slice(), mime),
            (&b"\x89PNG fake"[..], "image/png")
        );
        assert!(d.shown_file(&s, "../../etc/passwd").is_err());
        let ev = d.events(&s, 0, 100).unwrap();
        assert!(ev.iter().any(|e| matches!(&e.kind,
            EventKind::FileShared { name, caption: Some(c), .. } if name == "umap.png" && c == "UMAP")));

        d.forget_session(&s).unwrap();
        assert!(d.shown_file(&s, &file).is_err());
    }

    /// A PDF a reply names opens on the phone: by its path, or by its bare name from
    /// a subfolder; nothing outside the session's folder, nothing but PDFs and images.
    #[test]
    fn a_mentioned_pdf_opens_and_nothing_else_does() {
        use crate::store::Store;
        use styr_core::ids::{AgentKind, NativeSessionRef};
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("skrivbok");
        std::fs::create_dir_all(repo.join("out")).unwrap();
        std::fs::write(repo.join("out/BOOK.pdf"), b"%PDF-1.7").unwrap();
        std::fs::write(repo.join("notes.txt"), b"notes").unwrap();
        std::fs::write(repo.join(".env"), b"secret").unwrap();
        std::fs::write(tmp.path().join("outside.pdf"), b"%PDF").unwrap();
        let native = NativeSessionRef::new(AgentKind::Antigravity, "n");
        let mut up = SessionUpdate::for_native(native.clone());
        up.cwd = Some(repo.clone());
        d.ingest(&up, EventSource::Daemon, vec![]).unwrap();
        let s = d.set_sharing(&native, false).unwrap();
        assert!(d.mentioned_file(&s, "out/BOOK.pdf").is_err(), "not shared");
        d.set_sharing(&native, true).unwrap();

        let (bytes, mime, name) = d.mentioned_file(&s, "./out/BOOK.pdf").unwrap();
        assert_eq!(
            (bytes.as_slice(), mime, name.as_str()),
            (&b"%PDF-1.7"[..], "application/pdf", "BOOK.pdf")
        );
        assert_eq!(
            d.mentioned_file(&s, "BOOK.pdf").unwrap().2,
            "BOOK.pdf",
            "found by name"
        );
        let abs = repo.join("out/BOOK.pdf");
        assert!(
            d.mentioned_file(&s, abs.to_str().unwrap()).is_ok(),
            "absolute, inside"
        );
        assert!(d.mentioned_file(&s, "notes.txt").is_ok(), "a document");
        assert!(
            d.mentioned_file(&s, ".env").is_err(),
            "not a kind the phone opens"
        );
        assert!(
            d.mentioned_file(&s, "../outside.pdf").is_err(),
            "outside the folder"
        );
        let out = tmp.path().join("outside.pdf");
        assert!(d.mentioned_file(&s, out.to_str().unwrap()).is_err());
        assert!(d.mentioned_file(&s, "nope.pdf").is_err());

        // Named in another shared session (one in another folder): found there.
        let other = tmp.path().join("styrman");
        std::fs::create_dir_all(&other).unwrap();
        let native2 = NativeSessionRef::new(AgentKind::Claude, "m");
        let mut up2 = SessionUpdate::for_native(native2.clone());
        up2.cwd = Some(other.clone());
        d.ingest(&up2, EventSource::Daemon, vec![]).unwrap();
        let s2 = d.set_sharing(&native2, true).unwrap();
        assert_eq!(d.mentioned_file(&s2, "BOOK.pdf").unwrap().2, "BOOK.pdf");
        assert!(
            d.mentioned_file(&s2, "../outside.pdf").is_err(),
            "still nothing outside"
        );
        d.set_sharing(&native, false).unwrap();
        assert!(
            d.mentioned_file(&s2, "BOOK.pdf").is_err(),
            "not once that session isn't shared"
        );
    }

    #[test]
    fn only_kinds_a_phone_can_show() {
        assert_eq!(mime_of(Path::new("fig/umap.PNG")), Some("image/png"));
        assert_eq!(mime_of(Path::new("report.pdf")), Some("application/pdf"));
        assert_eq!(mime_of(Path::new("data.csv")), Some("text/csv"));
        assert_eq!(mime_of(Path::new("main.rs")), None);
        assert_eq!(mime_of(Path::new("Makefile")), None);
    }
}
