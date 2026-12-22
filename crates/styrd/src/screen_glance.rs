//! "Glance at Mac screen": one still picture, only when the owner asks. The
//! capture is written to a private folder, scaled, read and deleted at once; the
//! bytes then stay in memory until the asking device fetches them (once, or for a
//! minute). Nothing is kept and nothing about the picture is logged.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Where the app fetches the picture: `GET /v1/file/screen-glance/{token}`.
pub(crate) const FILE_SESSION: &str = "screen-glance";

const BETWEEN: Duration = Duration::from_secs(5);
const HELD_FOR: Duration = Duration::from_secs(60);
/// Together under the 10 s the app waits for a reply.
const CAPTURE_LIMIT: Duration = Duration::from_secs(5);
const SCALE_LIMIT: Duration = Duration::from_secs(4);
const LONG_SIDE: &str = "1600";

const PERMISSION: &str = "Allow Screen Recording for styrd in System Settings → Privacy & Security → Screen Recording";
const FAILED: &str = "Couldn't capture the screen. Is the Mac's display on and unlocked?";

/// The programs a glance runs. Tests put scripts here.
#[derive(Clone)]
pub struct CaptureTools {
    /// Run as `capture -x -t jpg <file>`.
    pub capture: PathBuf,
    /// Run as `scale -Z 1600 <file>`, changing the file in place.
    pub scale: PathBuf,
    /// Whether macOS lets this process record the screen.
    pub allowed: fn() -> bool,
}

#[cfg(target_os = "macos")]
fn system_tools() -> Option<CaptureTools> {
    Some(CaptureTools {
        capture: "/usr/sbin/screencapture".into(),
        scale: "/usr/bin/sips".into(),
        allowed: screen_recording_allowed,
    })
}

#[cfg(not(target_os = "macos"))]
fn system_tools() -> Option<CaptureTools> {
    None
}

/// Never asks twice: the request (which also lists styrd in System Settings) is
/// made at most once per daemon run.
#[cfg(target_os = "macos")]
fn screen_recording_allowed() -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        safe fn CGPreflightScreenCaptureAccess() -> bool;
        safe fn CGRequestScreenCaptureAccess() -> bool;
    }
    static ASKED: std::sync::Once = std::sync::Once::new();
    if CGPreflightScreenCaptureAccess() {
        return true;
    }
    ASKED.call_once(|| {
        CGRequestScreenCaptureAccess();
    });
    false
}

struct Held {
    device: String,
    bytes: Vec<u8>,
}

pub(crate) struct ScreenGlance {
    tools: Mutex<Option<CaptureTools>>,
    last: Mutex<HashMap<String, Instant>>,
    held: Arc<Mutex<HashMap<String, Held>>>,
}

impl Default for ScreenGlance {
    fn default() -> Self {
        Self {
            tools: Mutex::new(system_tools()),
            last: Default::default(),
            held: Default::default(),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl ScreenGlance {
    #[cfg(feature = "testkit")]
    pub(crate) fn set_tools(&self, tools: CaptureTools) {
        *lock(&self.tools) = Some(tools);
    }

    /// Take a picture for `device`: the token that fetches it, or what to tell
    /// the owner. `data_dir` is Styrman's own folder.
    pub(crate) async fn take(&self, device: &str, data_dir: &Path) -> Result<String, String> {
        {
            let mut last = lock(&self.last);
            last.retain(|_, at| at.elapsed() < BETWEEN);
            if last.contains_key(device) {
                return Err("Wait a few seconds before the next glance.".into());
            }
            last.insert(device.to_owned(), Instant::now());
        }
        let tools = lock(&self.tools)
            .clone()
            .ok_or("Screen glance only works on a Mac.")?;
        if !(tools.allowed)() {
            return Err(PERMISSION.into());
        }
        let bytes = capture(&tools, data_dir).await?;
        let token = ulid::Ulid::generate().to_string();
        lock(&self.held).insert(
            token.clone(),
            Held {
                device: device.to_owned(),
                bytes,
            },
        );
        let (held, expired) = (self.held.clone(), token.clone());
        tokio::spawn(async move {
            tokio::time::sleep(HELD_FOR).await;
            lock(&held).remove(&expired);
        });
        Ok(token)
    }

    /// The picture, once, for the device that asked.
    pub(crate) fn fetch(&self, device: &str, token: &str) -> Option<Vec<u8>> {
        let mut held = lock(&self.held);
        if held.get(token)?.device != device {
            return None;
        }
        held.remove(token).map(|h| h.bytes)
    }
}

fn private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Remove what a daemon that died mid-capture left behind (older than any live one).
fn sweep(tmp: &Path) {
    let Ok(entries) = std::fs::read_dir(tmp) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > HELD_FOR));
        if old && entry.file_name().to_string_lossy().starts_with("glance-") {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The folder (and the picture in it) is removed when this returns, however it goes.
async fn capture(tools: &CaptureTools, data_dir: &Path) -> Result<Vec<u8>, String> {
    let tmp = data_dir.join("tmp");
    sweep(&tmp);
    let dir = private_dir(&tmp)
        .and_then(|()| tempfile::Builder::new().prefix("glance-").tempdir_in(&tmp))
        .map_err(|_| "Couldn't make a temporary folder on the Mac.")?;
    let file = dir.path().join("screen.jpg");
    run(&tools.capture, &["-x", "-t", "jpg"], &file, CAPTURE_LIMIT).await?;
    if std::fs::metadata(&file).map_or(0, |m| m.len()) == 0 {
        return Err(FAILED.into());
    }
    run(&tools.scale, &["-Z", LONG_SIDE], &file, SCALE_LIMIT).await?;
    std::fs::read(&file).map_err(|_| FAILED.into())
}

async fn run(program: &Path, args: &[&str], file: &Path, limit: Duration) -> Result<(), String> {
    let status = tokio::process::Command::new(program)
        .args(args)
        .arg(file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status();
    match tokio::time::timeout(limit, status).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        _ => Err(FAILED.into()),
    }
}
