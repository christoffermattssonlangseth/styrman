//! A read-only file browser for the phone: list a folder and read a file, confined
//! to the person's home (or, in team mode, to the workspaces they belong to). Known
//! secret files are never served. See `api::files_list` / `api::files_read`.

use crate::policy::{Mode, Person, Role};
use serde::Serialize;
use std::path::{Component, Path, PathBuf};
use styr_core::ipc::WorkspaceInfo;

/// Entries one listing returns at most (the phone asks for the next page).
pub const PAGE: usize = 300;
pub const MAX_PAGE: usize = 1000;
/// A folder bigger than this is listed only this far.
pub const MAX_SCAN: usize = 20_000;
/// Text is read this much at a time by default, and at most this much per request.
pub const TEXT_CHUNK: u64 = 256 * 1024;
pub const MAX_TEXT_CHUNK: u64 = 2 * 1024 * 1024;
/// Images, PDFs and other whole files bigger than this aren't sent.
pub const MAX_WHOLE: u64 = 32 * 1024 * 1024;

pub const SECRET: &str = "not shown for safety: it may hold passwords or keys";

/// What a phone may browse: `roots` (canonical) and the home they're inside.
#[derive(Debug, Clone)]
pub struct Scope {
    pub home: PathBuf,
    pub roots: Vec<PathBuf>,
}

impl Scope {
    /// Personal mode and the owner: the whole home. Anyone else in team mode: the
    /// workspaces they're a member of (and only their parts inside the home).
    pub fn for_person(
        mode: Mode,
        person: Option<&Person>,
        workspaces: &[WorkspaceInfo],
        home: &Path,
    ) -> Self {
        let home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
        let everything = mode == Mode::Personal || person.is_some_and(|p| p.role == Role::Owner);
        let roots = if everything {
            // Agents' scratchpads (previews they link to) live outside the home.
            std::iter::once(home.clone()).chain(agent_temp_root()).collect()
        } else {
            let Some(person) = person else {
                return Self {
                    home,
                    roots: vec![],
                };
            };
            let mut roots: Vec<PathBuf> = workspaces
                .iter()
                .filter(|w| w.people.iter().any(|p| p.id == person.id))
                .filter_map(|w| w.path.canonicalize().ok())
                .filter(|p| p.starts_with(&home))
                .collect();
            roots.sort();
            roots.dedup();
            roots
        };
        Self { home, roots }
    }

    #[cfg(test)]
    fn with_root(mut self, root: &Path) -> Self {
        self.roots.push(root.canonicalize().unwrap());
        self
    }

    fn root_of(&self, path: &Path) -> Option<&PathBuf> {
        self.roots
            .iter()
            .filter(|r| path.starts_with(r))
            .max_by_key(|r| r.components().count())
    }
}

/// Claude Code's temp folder for this user (`/tmp/claude-<uid>`), where agents keep
/// scratchpads and the previews they link to. Only if this user owns it and nobody
/// else can write to it.
fn agent_temp_root() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    let root = Path::new("/tmp").join(format!("claude-{me}")).canonicalize().ok()?;
    let meta = std::fs::metadata(&root).ok()?;
    (meta.is_dir() && meta.uid() == me && meta.mode() & 0o022 == 0).then_some(root)
}

#[derive(Debug)]
pub struct FileError {
    pub status: u16,
    pub message: String,
}

impl FileError {
    fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
    fn not_found() -> Self {
        Self::new(404, "it doesn't exist (or was moved)")
    }
    fn outside() -> Self {
        Self::new(403, "that's outside the folders you can browse")
    }
    fn secret() -> Self {
        Self::new(403, SECRET)
    }
}

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

type Result<T> = std::result::Result<T, FileError>;

/// A name that usually holds secrets: never served, even with hidden files shown.
pub fn secret_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with(".env")
        || n.ends_with(".pem")
        || n.ends_with(".key")
        || n.ends_with(".p12")
        || n.ends_with(".pfx")
        || n.ends_with(".keychain")
        || n.ends_with(".keychain-db")
        || n.starts_with("id_")
        || n.starts_with("credentials")
        || matches!(
            n.as_str(),
            ".netrc"
                | ".aws"
                | ".ssh"
                | ".gnupg"
                | "keychains"
                | ".pgpass"
                | ".npmrc"
                | ".pypirc"
                | ".git-credentials"
                | ".docker"
                | ".kube"
                | "auth.json"
                | ".credentials.json"
                | "cookies"
                | "cookies.binarycookies"
                | "login data"
        )
}

/// Folders under the home that hold sign-in tokens though their names look ordinary:
/// Styrman's own (phone tokens), the GitHub CLI's, browsers' profiles.
const SECRET_DIRS: [&str; 6] = [
    "Library/Application Support/Styrman",
    ".config/gh",
    ".config/styrman",
    "Library/Application Support/Google/Chrome",
    "Library/Application Support/Firefox",
    "Library/Safari",
];

fn secret_path(path: &Path) -> bool {
    SECRET_DIRS.iter().any(|d| path.starts_with(d))
        || path.components().any(|c| match c {
            Component::Normal(n) => secret_name(&n.to_string_lossy()),
            _ => false,
        })
}

/// `raw` (absolute, `~/…`, or relative to the home) as a real path the scope allows:
/// symlinks and `..` resolved first, then checked; secret paths refused both as
/// written and as resolved. Empty: the home, or the first workspace.
pub fn resolve(scope: &Scope, raw: &str) -> Result<PathBuf> {
    let raw = raw.trim();
    let start = if scope.roots.contains(&scope.home) {
        scope.home.clone()
    } else {
        scope
            .roots
            .first()
            .cloned()
            .ok_or_else(|| FileError::new(403, "you aren't in any workspace on this machine"))?
    };
    let written = if raw.is_empty() {
        start
    } else if raw == "~" {
        scope.home.clone()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        scope.home.join(rest)
    } else {
        scope.home.join(raw) // an absolute `raw` replaces the home
    };
    if raw.contains('\0') {
        return Err(FileError::new(400, "bad path"));
    }
    resolve_path(scope, &written)
}

/// Check a path whose base folder has already been chosen by the caller.
pub(crate) fn resolve_path(scope: &Scope, written: &Path) -> Result<PathBuf> {
    let real = written.canonicalize().map_err(|_| FileError::not_found())?;
    check_path(scope, written, &real)?;
    Ok(real)
}

/// Check a canonical path and the spelling through which it was requested.
pub(crate) fn check_path(scope: &Scope, written: &Path, real: &Path) -> Result<()> {
    let Some(root) = scope.root_of(real) else {
        return Err(FileError::outside());
    };
    let below_home = |p: &Path| p.strip_prefix(&scope.home).map(Path::to_path_buf).ok();
    if below_home(real).is_some_and(|p| secret_path(&p))
        || below_home(written).is_some_and(|p| secret_path(&p))
        || real.strip_prefix(root).is_ok_and(secret_path)
    {
        return Err(FileError::secret());
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Dir,
    File,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GitMark {
    Modified,
    New,
    Ignored,
}

#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub name: String,
    pub kind: Kind,
    pub size: u64,
    pub modified_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git: Option<GitMark>,
    /// A symlink (shown as what it points to).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub link: bool,
    /// A secret file: listed, never opened.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub blocked: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Listing {
    pub path: String,
    pub home: String,
    /// The top of what may be browsed above `path` (the home or a workspace).
    pub root: String,
    pub parent: Option<String>,
    pub git_branch: Option<String>,
    pub entries: Vec<Entry>,
    pub total: usize,
    pub offset: usize,
    pub more: bool,
    /// The folder has more than `MAX_SCAN` entries: only the first were looked at.
    pub truncated: bool,
}

pub struct ListOptions {
    pub hidden: bool,
    pub offset: usize,
    pub limit: usize,
}

fn ms(t: std::io::Result<std::time::SystemTime>) -> i64 {
    t.ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// A page of `raw`'s entries: folders first, then by name.
pub fn list(scope: &Scope, raw: &str, opts: &ListOptions) -> Result<Listing> {
    let dir = resolve(scope, raw)?;
    if !dir.is_dir() {
        return Err(FileError::new(400, "that's a file, not a folder"));
    }
    let read =
        std::fs::read_dir(&dir).map_err(|e| FileError::new(403, format!("can't read it: {e}")))?;
    let mut names: Vec<(bool, String, std::fs::DirEntry)> = Vec::new();
    let mut truncated = false;
    for e in read.flatten() {
        if names.len() == MAX_SCAN {
            truncated = true;
            break;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        if !opts.hidden && name.starts_with('.') {
            continue;
        }
        let is_dir = match e.file_type() {
            Ok(t) if t.is_symlink() => e.path().is_dir(),
            Ok(t) => t.is_dir(),
            Err(_) => false,
        };
        names.push((is_dir, name, e));
    }
    names.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
    });
    let total = names.len();
    let limit = opts.limit.clamp(1, MAX_PAGE);
    let git = git_marks(&dir);
    let entries: Vec<Entry> = names
        .into_iter()
        .skip(opts.offset)
        .take(limit)
        .map(|(_, name, e)| {
            let link = e.file_type().is_ok_and(|t| t.is_symlink());
            let meta = std::fs::metadata(e.path()).or_else(|_| e.metadata()).ok();
            let kind = match &meta {
                Some(m) if m.is_dir() => Kind::Dir,
                Some(m) if m.is_file() => Kind::File,
                _ => Kind::Other,
            };
            Entry {
                git: git.as_ref().and_then(|g| g.1.get(&name).copied()),
                blocked: secret_name(&name),
                size: meta.as_ref().filter(|m| m.is_file()).map_or(0, |m| m.len()),
                modified_ms: meta.as_ref().map_or(0, |m| ms(m.modified())),
                name,
                kind,
                link,
            }
        })
        .collect();
    let root = scope.root_of(&dir).cloned().unwrap_or_default();
    let s = |p: &Path| p.to_string_lossy().into_owned();
    Ok(Listing {
        more: opts.offset + entries.len() < total,
        parent: (dir != root).then(|| dir.parent().map(s)).flatten(),
        path: s(&dir),
        home: s(&scope.home),
        root: s(&root),
        git_branch: git.and_then(|g| g.0),
        entries,
        total,
        offset: opts.offset,
        truncated,
    })
}

type Marks = (Option<String>, std::collections::HashMap<String, GitMark>);

/// The branch and each entry's git state when `dir` is in a repository. A folder
/// with changes inside is "modified"; ignored files inside don't mark it.
fn git_marks(dir: &Path) -> Option<Marks> {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let prefix = git(&["rev-parse", "--show-prefix"])?;
    let prefix = prefix.trim_end_matches('\n');
    let out = git(&[
        "status",
        "--porcelain=v1",
        "-z",
        "--branch",
        "--ignored",
        "--untracked-files=normal",
        "--",
        ".",
    ])?;
    Some(parse_status(&out, prefix))
}

fn parse_status(out: &str, prefix: &str) -> Marks {
    let mut branch = None;
    let mut marks = std::collections::HashMap::new();
    let mut items = out.split('\0');
    while let Some(item) = items.next() {
        if let Some(b) = item.strip_prefix("## ") {
            let b = b.split("...").next().unwrap_or(b);
            let b = b.strip_prefix("No commits yet on ").unwrap_or(b);
            branch = Some(b.to_owned());
            continue;
        }
        if item.len() < 4 {
            continue;
        }
        let (xy, path) = item.split_at(3);
        let xy = xy.trim_end();
        if xy.starts_with('R') || xy.starts_with('C') {
            items.next(); // the old name
        }
        let mark = match xy {
            "!!" => GitMark::Ignored,
            "??" => GitMark::New,
            x if x.starts_with('A') => GitMark::New,
            _ => GitMark::Modified,
        };
        let Some(rest) = path.strip_prefix(prefix) else {
            continue;
        };
        let rest = rest.trim_end_matches('/');
        let (name, deeper) = match rest.split_once('/') {
            Some((n, _)) => (n, true),
            None => (rest, false),
        };
        if name.is_empty() {
            continue;
        }
        if !deeper {
            marks.insert(name.to_owned(), mark);
        } else if mark != GitMark::Ignored {
            marks.entry(name.to_owned()).or_insert(GitMark::Modified);
        }
    }
    (branch, marks)
}

#[derive(Debug)]
pub struct FileRead {
    pub path: PathBuf,
    pub name: String,
    pub mime: &'static str,
    pub bytes: Vec<u8>,
    pub size: u64,
    pub offset: u64,
    /// Only part of the file was sent.
    pub partial: bool,
}

const CODE_EXT: &[&str] = &[
    "rs", "swift", "py", "js", "ts", "tsx", "jsx", "go", "c", "h", "cc", "cpp", "hpp", "m", "java",
    "kt", "rb", "sh", "zsh", "bash", "fish", "toml", "yaml", "yml", "xml", "css", "scss", "sql",
    "r", "jl", "lua", "php", "cs", "ini", "cfg", "conf", "lock", "gradle", "tex", "bib", "ipynb",
    "vue", "svelte", "dart", "scala", "ex", "exs", "hs", "ml", "zig", "nix", "proto", "graphql",
    "diff", "patch", "env", "plist", "rst", "org", "adoc",
];

/// The content type the phone shows `path` as: known kinds by extension, source
/// code as text, anything else text when it looks like text.
fn content_type(path: &Path, head: &[u8]) -> &'static str {
    if let Some(m) = crate::shown::mime_of(path) {
        return m;
    }
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if CODE_EXT.contains(&ext.as_str())
        || matches!(
            name.as_str(),
            "Makefile" | "Dockerfile" | "LICENSE" | "README" | ".gitignore" | "Gemfile"
        )
    {
        return "text/plain";
    }
    if looks_like_text(head) {
        "text/plain"
    } else {
        "application/octet-stream"
    }
}

fn looks_like_text(head: &[u8]) -> bool {
    if head.contains(&0) {
        return false;
    }
    match std::str::from_utf8(head) {
        Ok(_) => true,
        // A character cut at the end of the sample is still text.
        Err(e) => e.error_len().is_none() && head.len() - e.valid_up_to() < 4,
    }
}

fn is_text(mime: &str) -> bool {
    mime.starts_with("text/") || mime == "application/json"
}

/// Read `raw`: text from `offset`, at most `max` bytes (a chunk by default), marked
/// partial when more follows; anything else whole, up to `MAX_WHOLE`.
pub fn read(scope: &Scope, raw: &str, offset: u64, max: Option<u64>) -> Result<FileRead> {
    use std::io::{Read, Seek, SeekFrom};
    let path = resolve(scope, raw)?;
    let meta = std::fs::metadata(&path).map_err(|_| FileError::not_found())?;
    if meta.is_dir() {
        return Err(FileError::new(400, "that's a folder"));
    }
    if !meta.is_file() {
        return Err(FileError::new(400, "not a regular file"));
    }
    let size = meta.len();
    let mut f = std::fs::File::open(&path)
        .map_err(|e| FileError::new(403, format!("can't open it: {e}")))?;
    let mut head = vec![0u8; 4096.min(size as usize)];
    f.read_exact(&mut head)
        .map_err(|e| FileError::new(500, format!("can't read it: {e}")))?;
    let mime = content_type(&path, &head);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let (offset, len) = if is_text(mime) {
        let offset = offset.min(size);
        let len = max.unwrap_or(TEXT_CHUNK).clamp(1, MAX_TEXT_CHUNK);
        (offset, len.min(size - offset))
    } else {
        if size > MAX_WHOLE {
            return Err(FileError::new(
                413,
                format!("too big to open on the phone ({} MB)", size / 1_000_000),
            ));
        }
        (0, size)
    };
    let mut bytes = vec![0u8; len as usize];
    f.seek(SeekFrom::Start(offset))
        .and_then(|_| f.read_exact(&mut bytes))
        .map_err(|e| FileError::new(500, format!("can't read it: {e}")))?;
    Ok(FileRead {
        partial: offset > 0 || offset + len < size,
        path,
        name,
        mime,
        bytes,
        size,
        offset,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use styr_core::ipc::WorkspacePersonInfo;

    fn person(id: &str, role: Role) -> Person {
        Person {
            id: id.into(),
            name: id.into(),
            role,
        }
    }

    fn workspace(path: &Path, members: &[&str]) -> WorkspaceInfo {
        WorkspaceInfo {
            id: path.display().to_string(),
            name: "w".into(),
            path: path.into(),
            created_ms: 0,
            people: members
                .iter()
                .map(|m| WorkspacePersonInfo {
                    id: (*m).into(),
                    name: (*m).into(),
                    role: "member".into(),
                    approver: false,
                })
                .collect(),
            allow: vec![],
            rules: vec![],
        }
    }

    /// home/{notes.md, .hidden, .env, .ssh/id_rsa, server.pem, project/{a.rs, sub/b.txt}},
    /// and outside/secret.txt beside the home.
    #[test]
    fn token_stores_are_secret() {
        for p in [
            "Library/Application Support/Styrman/styrd.sqlite",
            ".config/gh/hosts.yml",
            ".codex/auth.json",
            ".claude/.credentials.json",
            "work/.git-credentials",
            ".docker/config.json",
            "Library/Application Support/Google/Chrome/Default/Cookies",
        ] {
            assert!(secret_path(Path::new(p)), "{p}");
        }
        assert!(!secret_path(Path::new("work/styrman/README.md")));
    }

    fn tree() -> (tempfile::TempDir, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::create_dir_all(home.join("project/sub")).unwrap();
        fs::create_dir_all(t.path().join("outside")).unwrap();
        fs::write(home.join("notes.md"), "# Notes\n").unwrap();
        fs::write(home.join(".hidden"), "h").unwrap();
        fs::write(home.join(".env"), "TOKEN=1").unwrap();
        fs::write(home.join(".ssh/id_rsa"), "KEY").unwrap();
        fs::write(home.join("server.pem"), "PEM").unwrap();
        fs::write(home.join("project/a.rs"), "fn main() {}\n").unwrap();
        fs::write(home.join("project/sub/b.txt"), "b").unwrap();
        fs::write(t.path().join("outside/secret.txt"), "out").unwrap();
        let home = home.canonicalize().unwrap();
        (t, home)
    }

    fn mine(home: &Path) -> Scope {
        Scope::for_person(Mode::Personal, None, &[], home)
    }

    fn opts(hidden: bool) -> ListOptions {
        ListOptions {
            hidden,
            offset: 0,
            limit: PAGE,
        }
    }

    fn names(l: &Listing) -> Vec<&str> {
        l.entries.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn lists_folders_first_and_hides_dotfiles_unless_asked() {
        let (_t, home) = tree();
        let s = mine(&home);
        let l = list(&s, "", &opts(false)).unwrap();
        assert_eq!(names(&l), ["project", "notes.md", "server.pem"]);
        assert_eq!(l.parent, None, "the home is the top");
        assert!(l.entries[2].blocked, "a key is listed but locked");
        assert_eq!(l.entries[1].size, 8);
        let l = list(&s, "~", &opts(true)).unwrap();
        assert_eq!(
            names(&l),
            [
                ".ssh",
                "project",
                ".env",
                ".hidden",
                "notes.md",
                "server.pem"
            ]
        );
        let sub = list(&s, "project", &opts(false)).unwrap();
        assert_eq!(sub.parent.as_deref(), Some(home.to_str().unwrap()));
    }

    #[test]
    fn secrets_are_never_served() {
        let (_t, home) = tree();
        let s = mine(&home);
        for p in [".env", ".ssh/id_rsa", "server.pem", "~/.ssh"] {
            let e = read(&s, p, 0, None)
                .err()
                .or(list(&s, p, &opts(true)).err());
            assert_eq!(e.unwrap().message, SECRET, "{p}");
        }
        assert_eq!(list(&s, ".ssh", &opts(true)).unwrap_err().message, SECRET);
        // A harmless name that points at a key.
        std::os::unix::fs::symlink(home.join(".ssh/id_rsa"), home.join("notes2.txt")).unwrap();
        assert_eq!(read(&s, "notes2.txt", 0, None).unwrap_err().message, SECRET);
        // A secret name that points at a harmless file.
        std::os::unix::fs::symlink(home.join("notes.md"), home.join(".env.local")).unwrap();
        assert_eq!(read(&s, ".env.local", 0, None).unwrap_err().message, SECRET);
    }

    #[test]
    fn nothing_outside_the_home() {
        let (t, home) = tree();
        let s = mine(&home);
        for p in [
            "..",
            "../outside/secret.txt",
            "project/../../outside/secret.txt",
            "/etc/hosts",
        ] {
            assert_eq!(read(&s, p, 0, None).unwrap_err().status, 403, "{p}");
        }
        std::os::unix::fs::symlink(t.path().join("outside"), home.join("out")).unwrap();
        assert_eq!(list(&s, "out", &opts(false)).unwrap_err().status, 403);
        assert_eq!(read(&s, "out/secret.txt", 0, None).unwrap_err().status, 403);
        assert_eq!(read(&s, "nope.txt", 0, None).unwrap_err().status, 404);
        // The link is listed; it just doesn't open.
        let l = list(&s, "", &opts(false)).unwrap();
        assert!(l.entries.iter().any(|e| e.name == "out" && e.link));
    }

    #[test]
    fn an_extra_root_outside_the_home_opens_but_keeps_secrets() {
        let (t, home) = tree();
        let scratch = t.path().join("outside");
        fs::write(scratch.join("preview.jpg"), b"\xff\xd8").unwrap();
        fs::write(scratch.join(".env"), "KEY=1").unwrap();
        let s = mine(&home).with_root(&scratch);
        let preview = scratch.join("preview.jpg");
        assert!(read(&s, preview.to_str().unwrap(), 0, None).is_ok());
        let env = scratch.join(".env");
        assert_eq!(read(&s, env.to_str().unwrap(), 0, None).unwrap_err().message, SECRET);
        // Still nothing else outside the home.
        assert_eq!(read(&s, "/etc/hosts", 0, None).unwrap_err().status, 403);
        // A team member's scope doesn't get it.
        let ws = [workspace(&home.join("project"), &["sam"])];
        let sam = Scope::for_person(Mode::Team, Some(&person("sam", Role::Member)), &ws, &home);
        assert_eq!(read(&sam, preview.to_str().unwrap(), 0, None).unwrap_err().status, 403);
    }

    #[test]
    fn agent_temp_root_is_only_a_private_folder_of_mine() {
        if let Some(root) = agent_temp_root() {
            use std::os::unix::fs::MetadataExt;
            let meta = fs::metadata(&root).unwrap();
            assert_eq!(meta.mode() & 0o022, 0);
            assert!(root.ends_with(format!("claude-{}", unsafe { libc::geteuid() })));
        }
    }

    #[test]
    fn team_members_see_only_their_workspaces() {
        let (_t, home) = tree();
        let ws = vec![workspace(&home.join("project"), &["sam"])];
        let sam = Scope::for_person(Mode::Team, Some(&person("sam", Role::Member)), &ws, &home);
        let ann = Scope::for_person(Mode::Team, Some(&person("ann", Role::Approver)), &ws, &home);
        let ada = Scope::for_person(Mode::Team, Some(&person("ada", Role::Owner)), &ws, &home);
        // Sam starts in the workspace, can't climb out of it.
        let l = list(&sam, "", &opts(false)).unwrap();
        assert_eq!(l.path, home.join("project").to_str().unwrap());
        assert_eq!(l.parent, None);
        assert_eq!(names(&l), ["sub", "a.rs"]);
        assert!(read(&sam, "~/project/sub/b.txt", 0, None).is_ok());
        assert_eq!(read(&sam, "~/notes.md", 0, None).unwrap_err().status, 403);
        assert_eq!(
            list(&sam, "~/project/..", &opts(false)).unwrap_err().status,
            403
        );
        // A link inside the workspace to elsewhere in the home doesn't help.
        std::os::unix::fs::symlink(home.join("notes.md"), home.join("project/n.md")).unwrap();
        assert_eq!(
            read(&sam, "~/project/n.md", 0, None).unwrap_err().status,
            403
        );
        // Not a member: nothing; the owner: the whole home.
        assert_eq!(list(&ann, "", &opts(false)).unwrap_err().status, 403);
        assert_eq!(
            read(&ann, "~/project/a.rs", 0, None).unwrap_err().status,
            403
        );
        assert!(read(&ada, "~/notes.md", 0, None).is_ok());
    }

    #[test]
    fn reads_text_in_chunks_and_binaries_whole() {
        let (_t, home) = tree();
        let s = mine(&home);
        let big: String = (0..1000).map(|i| format!("line {i}\n")).collect();
        fs::write(home.join("big.log"), &big).unwrap();
        let r = read(&s, "big.log", 0, Some(100)).unwrap();
        assert_eq!(
            (r.bytes.len(), r.size, r.partial),
            (100, big.len() as u64, true)
        );
        assert_eq!(r.mime, "text/plain");
        let r = read(&s, "big.log", 100, Some(10_000_000)).unwrap();
        assert_eq!(r.bytes.len(), big.len() - 100);
        let r = read(&s, "project/a.rs", 0, None).unwrap();
        assert_eq!((r.mime, r.partial), ("text/plain", false));
        assert_eq!(r.name, "a.rs");
        fs::write(home.join("pic.png"), [0x89, b'P', b'N', b'G', 0, 1, 2]).unwrap();
        let r = read(&s, "pic.png", 5, Some(1)).unwrap();
        assert_eq!((r.mime, r.bytes.len(), r.partial), ("image/png", 7, false));
        fs::write(home.join("blob"), [1u8, 0, 2]).unwrap();
        assert_eq!(
            read(&s, "blob", 0, None).unwrap().mime,
            "application/octet-stream"
        );
        fs::write(home.join("plain"), "just words").unwrap();
        assert_eq!(read(&s, "plain", 0, None).unwrap().mime, "text/plain");
        assert_eq!(read(&s, "project", 0, None).unwrap_err().status, 400);
    }

    #[test]
    fn pages_big_folders() {
        let (_t, home) = tree();
        for i in 0..25 {
            fs::write(home.join(format!("project/sub/f{i:02}")), "x").unwrap();
        }
        let s = mine(&home);
        let o = |offset| ListOptions {
            hidden: false,
            offset,
            limit: 10,
        };
        let a = list(&s, "project/sub", &o(0)).unwrap();
        assert_eq!((a.entries.len(), a.total, a.more), (10, 26, true));
        let c = list(&s, "project/sub", &o(20)).unwrap();
        assert_eq!((c.entries.len(), c.more), (6, false));
        assert_eq!(c.entries[5].name, "f24");
    }

    #[test]
    fn git_marks_entries() {
        let out = "## main...origin/main\0 M src/lib.rs\0?? src/new.rs\0!! src/target/\0?? src/gen/\0R  src/b.rs\0src/a.rs\0!! src/deep/x.o\0 M other/y\0";
        let (branch, m) = parse_status(out, "src/");
        assert_eq!(branch.as_deref(), Some("main"));
        assert_eq!(m["lib.rs"], GitMark::Modified);
        assert_eq!(m["new.rs"], GitMark::New);
        assert_eq!(m["target"], GitMark::Ignored);
        assert_eq!(m["gen"], GitMark::New);
        assert_eq!(m["b.rs"], GitMark::Modified);
        assert!(
            !m.contains_key("deep"),
            "ignored files inside don't mark a folder"
        );
        assert!(!m.contains_key("a.rs") && !m.contains_key("other"));
        let (_, m) = parse_status(" M src/x/y.rs\0", "");
        assert_eq!(m["src"], GitMark::Modified);
    }

    #[test]
    fn git_marks_a_real_repo() {
        let (_t, home) = tree();
        let p = home.join("project");
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&p)
                .args(args)
                .output()
                .unwrap()
        };
        if !git(&["init", "-q"]).status.success() {
            return; // no git here
        }
        fs::write(p.join(".gitignore"), "ignored.txt\n").unwrap();
        fs::write(p.join("ignored.txt"), "i").unwrap();
        git(&["add", "a.rs"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "x",
        ]);
        fs::write(p.join("a.rs"), "changed").unwrap();
        let l = list(&mine(&home), "project", &opts(true)).unwrap();
        let mark = |n: &str| l.entries.iter().find(|e| e.name == n).unwrap().git;
        assert_eq!(mark("a.rs"), Some(GitMark::Modified));
        assert_eq!(mark("sub"), Some(GitMark::New));
        assert_eq!(mark("ignored.txt"), Some(GitMark::Ignored));
        assert!(l.git_branch.is_some());
    }
}
