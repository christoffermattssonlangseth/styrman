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
        let Some(s) = self.summary(session)?.filter(|s| s.shared) else {
            bail!("this session isn't shared with the phone; type /styr in it first");
        };
        let mime = mime_of(path).with_context(|| {
            format!(
                "{} isn't a kind the phone can show (images: png, jpg, gif, webp, heic, tiff, svg; or pdf)",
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

    /// Remove a forgotten session's shown files.
    pub fn forget_shown(&self, session: &SessionId) {
        if let Some(d) = self.data_dir_path() {
            let _ = std::fs::remove_dir_all(folder(&d, session));
        }
    }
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
        let other = tmp.path().join("notes.csv");
        std::fs::write(&other, b"a,b").unwrap();

        let s = d.set_sharing(&native, false).unwrap();
        assert!(d.show_file(&s, &fig, None).is_err(), "not shared");
        d.set_sharing(&native, true).unwrap();
        assert!(d.show_file(&s, &other, None).is_err(), "not an image");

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

    #[test]
    fn only_kinds_a_phone_can_show() {
        assert_eq!(mime_of(Path::new("fig/umap.PNG")), Some("image/png"));
        assert_eq!(mime_of(Path::new("report.pdf")), Some("application/pdf"));
        assert_eq!(mime_of(Path::new("data.csv")), None);
        assert_eq!(mime_of(Path::new("Makefile")), None);
    }
}
