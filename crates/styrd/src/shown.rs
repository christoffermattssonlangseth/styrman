//! Files an agent shows you (`styr show <file>`): a figure, a screenshot, a PDF.
//!
//! styrd copies the file into its data folder, `shown/<session>/`, so the phone
//! still sees it after the agent overwrites or deletes the original, and adds a
//! `file_shared` event to the session. The phone fetches the copy with
//! `GET /v1/file/{session}/{file}` (device token). Shared sessions only; the copies
//! go when the session is forgotten.

use crate::daemon::Daemon;
use crate::files::{self, Scope};
use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::ffi::CString;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};
use styr_core::event::{EventKind, EventSource};
use styr_core::goal_report::ReportImage;
use styr_core::ids::SessionId;
use styr_core::ipc::SessionUpdate;

/// Largest file shown (a phone has to download it).
pub const MAX_BYTES: u64 = 25 * 1024 * 1024;

pub struct MentionedFile {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    pub path: PathBuf,
}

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

fn tidy_caption(caption: Option<String>) -> Option<String> {
    caption
        .map(|c| c.trim().to_owned())
        .filter(|c| !c.is_empty())
}

/// The type and size of a file the phone can be shown, or why it can't.
pub(crate) fn shown_kind(path: &Path) -> Result<(&'static str, u64)> {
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
    Ok((mime, meta.len()))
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
        let (s, kept) = self.keep_shown(session, path, caption.clone(), Some(hints))?;
        let native = styr_core::ids::NativeSessionRef::new(s.agent, s.native_id.clone());
        let file = kept.file.clone();
        self.ingest(
            &SessionUpdate::for_native(native),
            EventSource::Daemon,
            vec![EventKind::FileShared {
                file: kept.file,
                name: kept.name,
                mime: kept.mime,
                bytes: kept.bytes,
                caption: tidy_caption(caption),
            }],
        )?;
        Ok(file)
    }

    /// Copy `path` where the phone can fetch it and keep it as a result, without
    /// adding a timeline row. Without `hints` it isn't kept as a result yet (see
    /// [`Daemon::record_shown`]).
    pub(crate) fn keep_shown(
        &self,
        session: &SessionId,
        path: &Path,
        caption: Option<String>,
        hints: Option<&crate::daemon::results::Hints>,
    ) -> Result<(styr_core::ipc::SessionSummary, ReportImage)> {
        let Some(s) = self.summary(session)?.filter(|s| s.shared) else {
            bail!("this session isn't shared with the phone; type /styr in it first");
        };
        let (mime, bytes) = shown_kind(path)?;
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
        let caption = tidy_caption(caption);
        // Kept as a result with its provenance (the lab notebook). Never stops the show.
        if let Some(hints) = hints
            && let Err(e) = self.record_result(&s, path, mime, caption, hints)
        {
            tracing::warn!(path = %path.display(), "couldn't save the result: {e:#}");
        }
        let kept = ReportImage {
            file,
            name,
            mime: mime.into(),
            bytes,
        };
        Ok((s, kept))
    }

    /// Keep an already copied file as a result.
    pub(crate) fn record_shown(&self, session: &SessionId, path: &Path, caption: &str) {
        let Ok(Some(s)) = self.summary(session) else {
            return;
        };
        let Some(mime) = mime_of(path) else { return };
        let hints = crate::daemon::results::Hints::default();
        if let Err(e) = self.record_result(&s, path, mime, Some(caption.into()), &hints) {
            tracing::warn!(path = %path.display(), "couldn't save the result: {e:#}");
        }
    }

    pub(crate) fn remove_shown(&self, session: &SessionId, file: &str) {
        if let Some(data) = self.data_dir_path() {
            let _ = std::fs::remove_file(folder(&data, session).join(file));
        }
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

    /// A shown image or PDF, for another app (docs/apps.md): the type is checked before
    /// anything is read, only a plain file is opened, and at most `MAX_BYTES` are read.
    pub(crate) fn shown_picture(
        &self,
        session: &SessionId,
        file: &str,
    ) -> Result<(Vec<u8>, &'static str)> {
        if file.is_empty() || crate::uploads::safe_name(file) != file || file.contains("..") {
            bail!("no such file");
        }
        let mime = mime_of(Path::new(file))
            .filter(|m| m.starts_with("image/") || *m == "application/pdf")
            .context("no such file")?;
        let path = folder(&self.data_dir_path().context("no data folder")?, session).join(file);
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .context("no such file")?;
        let meta = opened.metadata()?;
        if !meta.is_file() || meta.len() > MAX_BYTES {
            bail!("no such file");
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        opened.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            bail!("no such file");
        }
        Ok((bytes, mime))
    }

    /// A file the session mentions or changed (a PDF, image or document), for the phone
    /// to open: `path` as written, relative to the session's folder or absolute. A
    /// bare name is also looked for below each shared session's folder, breadth-first
    /// and within a time limit: this session's folder first, or last when it is the
    /// home folder. Every match must be allowed by the file browser.
    pub fn mentioned_file_for(
        &self,
        session: &SessionId,
        path: &str,
        person: Option<&crate::policy::Person>,
    ) -> Result<MentionedFile> {
        self.mentioned_file_in_scope(session, path, &self.file_scope(person)?)
    }

    fn mentioned_file_in_scope(
        &self,
        session: &SessionId,
        path: &str,
        scope: &Scope,
    ) -> Result<MentionedFile> {
        let s = self
            .summary(session)?
            .filter(|s| s.shared)
            .context("no such session")?;
        let path = path.trim().trim_start_matches("./");
        let own = s.cwd.clone().context("this session has no folder")?;
        let absolute = path.strip_prefix("~/").map(|rest| scope.home.join(rest));
        let absolute = absolute.as_deref().or_else(|| {
            let path = Path::new(path);
            path.is_absolute().then_some(path)
        });
        if let Some(written) = absolute {
            // Explicit paths may also name browsable files outside session folders.
            // A path written inside a session folder must still resolve inside it.
            let root = match absolute_root(&own, written)? {
                Some(root) => Some(root),
                None => {
                    let mut closest = None;
                    for peer in self.peers(Some(&s.id))?.into_iter().filter_map(|p| p.cwd) {
                        if let Some(root) = absolute_root(&peer, written)?
                            && closest.as_ref().is_none_or(|other: &PathBuf| {
                                root.components().count() > other.components().count()
                            })
                        {
                            closest = Some(root);
                        }
                    }
                    closest
                }
            };
            return DocumentCandidate::resolve(scope, written, root.as_deref())?.read(scope);
        }

        // The home folder holds every other folder, so when it is this session's own
        // folder it goes last: searching it first would use up the budget before any
        // peer's folder is looked at.
        let own_is_home = own.canonicalize().unwrap_or_else(|_| own.clone()) == scope.home;
        let mut roots = Vec::new();
        if !own_is_home {
            roots.push(own.clone());
        }
        roots.extend(self.peers(Some(&s.id))?.into_iter().filter_map(|p| p.cwd));
        if own_is_home {
            roots.push(own.clone());
        }
        let deadline = Instant::now() + FIND_TIME;
        let mut searched = std::collections::HashSet::new();
        for root in roots {
            if searched.insert(root.clone())
                && let Some(candidate) = find_in(scope, &root, path, deadline)?
            {
                return candidate.read(scope);
            }
        }
        let here = own
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        bail!("it isn't in {here} or the other shared sessions' folders")
    }

    /// Remove a forgotten session's shown files.
    pub fn forget_shown(&self, session: &SessionId) {
        if let Some(d) = self.data_dir_path() {
            let _ = std::fs::remove_dir_all(folder(&d, session));
        }
    }
}

fn absolute_root(root: &Path, written: &Path) -> Result<Option<PathBuf>> {
    match root.canonicalize() {
        Ok(real) if written.starts_with(root) || written.starts_with(&real) => Ok(Some(real)),
        Err(error) if written.starts_with(root) => {
            Err(error).context("can't resolve session folder")
        }
        _ => Ok(None),
    }
}

fn find_in(
    scope: &Scope,
    root: &Path,
    path: &str,
    deadline: Instant,
) -> Result<Option<DocumentCandidate>> {
    let written = root.join(path);
    match written.symlink_metadata() {
        Ok(_) => {
            let real_root = root
                .canonicalize()
                .context("can't resolve session folder")?;
            return DocumentCandidate::resolve(scope, &written, Some(&real_root)).map(Some);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("can't inspect document"),
    }
    if path.contains('/') {
        return Ok(None);
    }
    match root.canonicalize() {
        Ok(real_root) => Ok(find_below(root, path, deadline, |written| {
            DocumentCandidate::resolve(scope, written, Some(&real_root)).ok()
        })),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("can't resolve session folder"),
    }
}

struct DocumentCandidate {
    path: PathBuf,
    root: Option<PathBuf>,
    metadata: Metadata,
}

impl DocumentCandidate {
    fn resolve(scope: &Scope, written: &Path, root: Option<&Path>) -> Result<Self> {
        let path =
            files::resolve_path(scope, written).map_err(|error| anyhow::anyhow!("{error}"))?;
        if root.is_some_and(|root| !path.starts_with(root)) {
            bail!("that's outside the session folder");
        }
        mime_of(&path).context("not a kind of file the phone can open")?;
        let metadata = path.symlink_metadata().context("can't inspect document")?;
        if !metadata.is_file() {
            bail!("not a file");
        }
        Ok(Self {
            path,
            root: root.map(Path::to_path_buf),
            metadata,
        })
    }

    fn read(self, scope: &Scope) -> Result<MentionedFile> {
        let file = open_without_symlinks(&self.path).context("can't open document")?;
        let metadata = file.metadata()?;
        let path = opened_path(&file).context("can't locate opened document")?;
        if !metadata.is_file()
            || metadata.dev() != self.metadata.dev()
            || metadata.ino() != self.metadata.ino()
        {
            bail!("document changed while opening it");
        }
        files::check_path(scope, &self.path, &path).map_err(|error| anyhow::anyhow!("{error}"))?;
        if self.root.is_some_and(|root| !path.starts_with(root)) {
            bail!("that's outside the session folder");
        }
        let mime = mime_of(&path).context("not a kind of file the phone can open")?;
        if metadata.len() > MAX_BYTES {
            bail!("too big to open on the phone");
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            bail!("too big to open on the phone");
        }
        Ok(MentionedFile { bytes, mime, path })
    }
}

// Open one component at a time relative to its already-open parent. Applying
// O_NOFOLLOW only to a full pathname would leave its parent directories exposed.
fn open_without_symlinks(path: &Path) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    const SEARCH: libc::c_int = libc::O_PATH;
    #[cfg(target_os = "macos")]
    const SEARCH: libc::c_int = libc::O_SEARCH;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    const SEARCH: libc::c_int = libc::O_RDONLY;
    const DIR_FLAGS: libc::c_int = SEARCH | libc::O_DIRECTORY | libc::O_NOFOLLOW;

    let mut parts = path.components().peekable();
    if parts.next() != Some(Component::RootDir) {
        return Err(io::Error::other("expected an absolute path"));
    }
    let mut parent = OpenOptions::new()
        .read(true)
        .custom_flags(DIR_FLAGS)
        .open("/")?;
    while let Some(Component::Normal(name)) = parts.next() {
        let name = CString::new(name.as_bytes())?;
        let flags = if parts.peek().is_some() {
            DIR_FLAGS
        } else {
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK
        };
        // SAFETY: parent is live, name is NUL-terminated, and no flags create a file.
        let fd =
            unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a new descriptor owned by this function.
        let opened = unsafe { File::from_raw_fd(fd) };
        if parts.peek().is_none() {
            return Ok(opened);
        }
        parent = opened;
    }
    Err(io::Error::other("expected a canonical file path"))
}

#[cfg(target_os = "macos")]
fn opened_path(file: &File) -> io::Result<PathBuf> {
    use std::ffi::OsStr;

    let mut path = [0u8; libc::MAXPATHLEN as usize];
    // SAFETY: F_GETPATH expects a writable MAXPATHLEN buffer and a live descriptor.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let end = path
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| io::Error::other("unterminated file path"))?;
    Ok(PathBuf::from(OsStr::from_bytes(&path[..end])))
}

#[cfg(target_os = "linux")]
fn opened_path(file: &File) -> io::Result<PathBuf> {
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn opened_path(_file: &File) -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "can't locate an open file on this platform",
    ))
}

/// How many folders below a shared folder a bare name is looked for in.
const FIND_DEPTH: usize = 5;
/// Entries read from one shared folder before the search moves on.
const FIND_ENTRIES: usize = 20_000;
/// Time allowed for one bare-name lookup across all shared folders.
const FIND_TIME: Duration = Duration::from_millis(1500);

/// The newest file called `name` within `FIND_DEPTH` folders of `root`, skipping hidden
/// folders and build output. The search is breadth-first, so a shallow match wins over
/// a deep one. It stops at `FIND_ENTRIES` entries or at `deadline`, keeping what it has.
fn find_below(
    root: &Path,
    name: &str,
    deadline: Instant,
    candidate: impl Fn(&Path) -> Option<DocumentCandidate>,
) -> Option<DocumentCandidate> {
    const SKIP: [&str; 5] = ["node_modules", "target", "build", "DerivedData", "venv"];
    let mut todo = VecDeque::from([(root.to_path_buf(), 0)]);
    let mut seen = 0;
    let mut best = None;
    'search: while let Some((dir, depth)) = todo.pop_front() {
        if Instant::now() >= deadline {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            seen += 1;
            if seen > FIND_ENTRIES {
                break 'search;
            }
            let n = e.file_name();
            let n = n.to_string_lossy();
            let Ok(kind) = e.file_type() else { continue };
            if kind.is_dir() {
                if depth < FIND_DEPTH && !n.starts_with('.') && !SKIP.contains(&n.as_ref()) {
                    todo.push_back((e.path(), depth + 1));
                }
            } else if n == name
                && let Some(document) = candidate(&e.path())
            {
                let at = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                if best.as_ref().is_none_or(|(t, _)| at > *t) {
                    best = Some((at, document));
                }
            }
        }
    }
    best.map(|(_, document)| document)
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
    /// a subfolder, within the shared folders and the reader's scope.
    #[test]
    fn a_mentioned_pdf_opens_and_nothing_else_does() {
        use crate::store::Store;
        use styr_core::ids::{AgentKind, NativeSessionRef};
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let repo = home.join("skrivbok");
        let other = home.join("styrman");
        let scope = Scope {
            home,
            roots: vec![repo.clone(), other.clone()],
        };
        let open = |session, path| d.mentioned_file_in_scope(session, path, &scope);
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
        assert!(open(&s, "out/BOOK.pdf").is_err(), "not shared");
        d.set_sharing(&native, true).unwrap();

        let abs = repo.join("out/BOOK.pdf");
        let file = open(&s, "./out/BOOK.pdf").unwrap();
        assert_eq!(file.bytes, b"%PDF-1.7");
        assert_eq!(file.mime, "application/pdf");
        assert_eq!(file.path, abs);
        assert_eq!(open(&s, "BOOK.pdf").unwrap().path, abs, "found by name");
        assert!(open(&s, abs.to_str().unwrap()).is_ok(), "absolute, inside");
        assert!(open(&s, "notes.txt").is_ok(), "a document");
        assert!(open(&s, ".env").is_err(), "blocked by the browser");
        assert!(open(&s, "../outside.pdf").is_err(), "outside the folder");
        let out = tmp.path().join("outside.pdf");
        assert!(open(&s, out.to_str().unwrap()).is_err());
        assert!(open(&s, "nope.pdf").is_err());

        // Named in another shared session (one in another folder): found there.
        std::fs::create_dir_all(&other).unwrap();
        let native2 = NativeSessionRef::new(AgentKind::Claude, "m");
        let mut up2 = SessionUpdate::for_native(native2.clone());
        up2.cwd = Some(other.clone());
        d.ingest(&up2, EventSource::Daemon, vec![]).unwrap();
        let s2 = d.set_sharing(&native2, true).unwrap();
        assert_eq!(open(&s2, "BOOK.pdf").unwrap().path, abs);
        assert!(
            open(&s2, "../outside.pdf").is_err(),
            "still nothing outside"
        );
        d.set_sharing(&native, false).unwrap();
        assert!(
            open(&s2, "BOOK.pdf").is_err(),
            "not once that session isn't shared"
        );
    }

    #[test]
    fn a_replaced_recursive_candidate_is_refused() {
        use std::fs;
        use std::os::unix::fs::symlink;

        for replacement in ["file", "symlink", "ancestor"] {
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path().canonicalize().unwrap();
            let repo = home.join("repo");
            let output = repo.join("output");
            let outside = home.join("outside");
            fs::create_dir_all(&output).unwrap();
            fs::create_dir_all(&outside).unwrap();
            let report = output.join("report.pdf");
            let other = outside.join("report.pdf");
            fs::write(&report, b"original").unwrap();
            fs::write(&other, b"replacement").unwrap();
            let scope = Scope {
                home,
                roots: vec![repo.clone()],
            };
            let far = Instant::now() + FIND_TIME;
            let candidate = find_in(&scope, &repo, "report.pdf", far).unwrap().unwrap();

            // Replace the selected name or its parent before opening the candidate.
            if replacement == "ancestor" {
                fs::rename(&output, repo.join("saved-output")).unwrap();
                symlink(&outside, &output).unwrap();
            } else {
                fs::rename(&report, output.join("saved.pdf")).unwrap();
                if replacement == "symlink" {
                    symlink(&other, &report).unwrap();
                } else {
                    fs::copy(&other, &report).unwrap();
                }
            }
            assert!(candidate.read(&scope).is_err(), "{replacement}");
        }
    }

    /// A bare name three folders down is found even when a sibling folder has more
    /// entries than the old search read in total.
    #[test]
    fn a_bare_name_deep_below_a_big_peer_folder_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let peer = home.join("reCORD");
        let noise = peer.join("noise");
        std::fs::create_dir_all(&noise).unwrap();
        for i in 0..5500 {
            std::fs::write(noise.join(format!("f{i}.txt")), b"x").unwrap();
        }
        let meeting = peer.join("docs/meetings/2026-12-21_overnight_findings");
        std::fs::create_dir_all(&meeting).unwrap();
        std::fs::write(meeting.join("fig.pdf"), b"%PDF-1.7").unwrap();
        let scope = Scope {
            home,
            roots: vec![peer.clone()],
        };
        let far = Instant::now() + FIND_TIME;
        let found = find_in(&scope, &peer, "fig.pdf", far).unwrap().unwrap();
        assert_eq!(found.read(&scope).unwrap().path, meeting.join("fig.pdf"));
    }

    /// A session in the home folder finds a bare name in a peer's folder before its own
    /// tree, even when the home tree holds a same-named file and a huge folder.
    #[test]
    fn a_home_session_finds_a_peers_file_first() {
        use crate::store::Store;
        use styr_core::ids::{AgentKind, NativeSessionRef};
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let peer = home.join("reCORD");
        let meeting = peer.join("docs/meetings");
        std::fs::create_dir_all(&meeting).unwrap();
        std::fs::write(meeting.join("fig.pdf"), b"%PDF-1.7 peer").unwrap();
        std::fs::write(home.join("fig.pdf"), b"%PDF-1.7 home").unwrap();
        let big = home.join("archive");
        std::fs::create_dir_all(&big).unwrap();
        for i in 0..5500 {
            std::fs::write(big.join(format!("f{i}.txt")), b"x").unwrap();
        }
        let scope = Scope {
            home: home.clone(),
            roots: vec![home.clone()],
        };
        let lead = NativeSessionRef::new(AgentKind::Claude, "lead");
        let mut up = SessionUpdate::for_native(lead.clone());
        up.cwd = Some(home.clone());
        d.ingest(&up, EventSource::Daemon, vec![]).unwrap();
        let s = d.set_sharing(&lead, true).unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "peer");
        let mut up2 = SessionUpdate::for_native(native.clone());
        up2.cwd = Some(peer.clone());
        d.ingest(&up2, EventSource::Daemon, vec![]).unwrap();
        d.set_sharing(&native, true).unwrap();

        let found = d.mentioned_file_in_scope(&s, "fig.pdf", &scope).unwrap();
        assert_eq!(found.path, meeting.join("fig.pdf"));
        assert_eq!(found.bytes, b"%PDF-1.7 peer");
    }

    /// The entry budget and the deadline end a search quietly: a missing name gives
    /// nothing, and nothing is read once the time is up.
    #[test]
    fn a_search_stops_at_its_budget_without_error() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let big = home.join("big");
        std::fs::create_dir_all(big.join("sub")).unwrap();
        for i in 0..(FIND_ENTRIES + 10) {
            std::fs::File::create(big.join(format!("f{i}.txt"))).unwrap();
        }
        std::fs::write(big.join("sub/fig.pdf"), b"%PDF-1.7").unwrap();
        let scope = Scope {
            home,
            roots: vec![big.clone()],
        };
        let far = Instant::now() + FIND_TIME;
        assert!(find_in(&scope, &big, "missing.pdf", far).unwrap().is_none());
        assert!(
            find_in(&scope, &big, "fig.pdf", Instant::now())
                .unwrap()
                .is_none(),
            "past the deadline nothing is read"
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
