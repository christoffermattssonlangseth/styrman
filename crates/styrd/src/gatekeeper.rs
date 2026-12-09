//! Codex programs that macOS hasn't let run yet. A Homebrew update brings new helper
//! programs (Codex 0.173 runs every command through `codex-code-mode-host`), each
//! marked as downloaded; the first time one starts, macOS waits for a click on Open at
//! the Mac. Until then Codex can't run any command ("gRPC code-mode host timed out"),
//! which looks like a broken agent from the phone. This finds them, to say so.

use std::path::{Path, PathBuf};

/// The quarantine flag macOS sets once the user agreed to open the file.
const USER_APPROVED: u32 = 0x40;

/// Codex's own programs (next to the real `codex`) that macOS still holds back.
pub fn held_codex_programs() -> Vec<PathBuf> {
    let Some(dir) = codex_bin().and_then(|b| b.parent().map(Path::to_owned)) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut held: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("codex"))
                && p.is_file()
        })
        .filter(|p| quarantine(p).as_deref().is_some_and(is_held))
        .collect();
    held.sort();
    held
}

/// The warning for the phone and `styr doctor`, if any program is held.
pub fn codex_warning() -> Option<String> {
    let held = held_codex_programs();
    if held.is_empty() {
        return None;
    }
    let names: Vec<String> = held
        .iter()
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    let paths: Vec<String> = held.iter().map(|p| p.display().to_string()).collect();
    Some(format!(
        "macOS hasn't approved Codex's {} yet (new since Codex was updated), so Codex can't run commands: they time out. At the Mac, run a command in Codex and click Open. Or, if you trust them, run: xattr -d com.apple.quarantine {}",
        names.join(", "),
        paths.join(" ")
    ))
}

/// A quarantine value ("0181;6b11630d;;UUID") of a file nobody agreed to open yet.
pub fn is_held(value: &str) -> bool {
    value
        .split(';')
        .next()
        .and_then(|f| u32::from_str_radix(f, 16).ok())
        .is_some_and(|flags| flags & USER_APPROVED == 0)
}

/// The real `codex` (symlinks followed), as a terminal's PATH would find it, past
/// Styrman's own wrappers (`~/.styrman/bin/codex` comes first on a set-up Mac).
fn codex_bin() -> Option<PathBuf> {
    real_bin("codex")
}

/// The real `name` binary (symlinks followed), as a terminal's PATH would find it,
/// past Styrman's own wrappers in `~/.styrman/bin`.
pub(crate) fn real_bin(name: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let ours = home.as_ref().map(|h| h.join(".styrman"));
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.extend(["/opt/homebrew/bin".into(), "/usr/local/bin".into()]);
    if let Some(home) = &home {
        dirs.push(home.join(".local/bin"));
    }
    dirs.into_iter()
        .map(|d| d.join(name))
        .filter(|p| p.is_file())
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .find(|p| !ours.as_ref().is_some_and(|o| p.starts_with(o)))
}

#[cfg(target_os = "macos")]
fn quarantine(path: &Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let name = c"com.apple.quarantine";
    let mut buf = [0u8; 256];
    // SAFETY: both strings are NUL-terminated and `buf` is writable for its length.
    let n = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
            0,
        )
    };
    (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).into_owned())
}

#[cfg(not(target_os = "macos"))]
fn quarantine(_: &Path) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The values on this Mac after Codex 0.173's update: `codex` was opened once,
    /// its new helpers never were.
    #[test]
    fn held_until_someone_opens_it() {
        assert!(is_held(
            "0181;6b11630d;;241EE0CA-131D-4BE0-84B3-B2EB2A03F2C3"
        ));
        assert!(!is_held(
            "01c1;6b11630d;;241EE0CA-131D-4BE0-84B3-B2EB2A03F2C3"
        ));
        assert!(!is_held("garbage"), "unreadable: don't warn");
    }

    /// What this Mac's Codex install looks like: `cargo test -p styrd gatekeeper -- --ignored --nocapture`.
    #[test]
    #[ignore = "reads this Mac's Codex install"]
    fn this_macs_codex() {
        println!("{:?}", codex_warning());
    }
}
