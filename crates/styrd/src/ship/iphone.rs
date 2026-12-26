//! Styrman's own iPhone app only goes onto a phone through `install-ios.sh`,
//! which tries the build in the simulator first, watches it on the phone and puts
//! the last good build back if it crashes. A recipe that installs some other way
//! would skip all that and could leave the owner without the app that ships and
//! undoes things, so Styrman's repository refuses it. Commands are read together
//! with the scripts they name; a program that hides what it does isn't seen.
//!
//! Before it builds for the phone, `install-ios.sh` runs the crash rehearsal
//! (`ios/scripts/crash-rehearsal.sh`: the app against the fake daemon in chaos
//! mode, random taps on every root), which refuses the install on any crash or
//! hang. That takes a while, so the install step must allow for it.

use super::config::Recipe;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use styr_core::ship::ShipStepKind;

const INSTALLER: &str = "install-ios.sh";
/// What puts an app on a connected phone.
const DIRECT: &[&str] = &[
    "devicectl",
    "ios-deploy",
    "ideviceinstaller",
    "cfgutil",
    "platform=iOS,",
];
const SCRIPTS_MAX: usize = 50;
/// The install step's time when it calls the installer: the rehearsal's builds
/// and taps, then the phone's build and three minutes of watching.
pub(super) const INSTALLER_MIN_SECS: u64 = 45 * 60;
const SCRIPT_BYTES_MAX: u64 = 512 * 1024;

/// Why `recipe` may not ship the Styrman checked out at `repo`, with the work as
/// it is in `tree`. Other repositories install as they like.
pub(super) fn problem(repo: &Path, tree: &Path, recipe: &Recipe) -> Option<String> {
    let styrman = |root: &Path| {
        root.join("ios/Styrman.xcodeproj").is_dir()
            && root.join("crates/styrd/Cargo.toml").is_file()
    };
    if !styrman(repo) && !styrman(tree) {
        return None;
    }
    for (kind, command) in recipe.commands() {
        if command.contains(INSTALLER) {
            if kind != ShipStepKind::Install || !calls_installer(repo, command) {
                return Some(format!(
                    "Call {INSTALLER} as a command of its own in [install], by its full path \
                     outside the shipped work and with \"$SHIP_COMMIT\"."
                ));
            }
            if recipe.install.timeout_secs < INSTALLER_MIN_SECS {
                return Some(format!(
                    "{INSTALLER} runs the crash rehearsal before it installs: give [install] \
                     timeout = \"{}m\" or more.",
                    INSTALLER_MIN_SECS / 60
                ));
            }
        } else if let Some(how) = installs_directly(repo, tree, command) {
            return Some(format!(
                "[{}] puts the app on an iPhone with {how}. Use {INSTALLER}, which checks that it \
                 launches and puts the last good build back if it crashes.",
                kind.as_str()
            ));
        }
    }
    None
}

/// `zsh /path/install-ios.sh "$SHIP_COMMIT"` and nothing else, so its failure is
/// the step's.
fn calls_installer(repo: &Path, command: &str) -> bool {
    let mut words: Vec<&str> = command.split_whitespace().collect();
    if matches!(words.first(), Some(&("zsh" | "bash" | "sh"))) {
        words.remove(0);
    }
    let &[script, commit] = words.as_slice() else {
        return false;
    };
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-~$\"{}".contains(c);
    if !script.chars().all(plain) || !matches!(unquoted(commit), "$SHIP_COMMIT" | "${SHIP_COMMIT}")
    {
        return false;
    }
    let Some(path) = expand(repo, unquoted(script)).filter(|p| p.is_absolute()) else {
        return false;
    };
    let (Ok(path), Ok(repo)) = (path.canonicalize(), repo.canonicalize()) else {
        return false;
    };
    // The shipped work must not bring its own.
    let ours = path.starts_with(&repo) && !path.starts_with(repo.join(".git"));
    path.file_name().is_some_and(|name| name == INSTALLER) && !ours
}

/// The first direct way to a phone in `command` or the scripts it runs.
fn installs_directly(repo: &Path, tree: &Path, command: &str) -> Option<&'static str> {
    let mut texts = vec![command.to_owned()];
    let mut seen = HashSet::new();
    while let Some(text) = texts.pop() {
        for line in text.lines().filter(|l| !l.trim_start().starts_with('#')) {
            if let Some(how) = DIRECT.iter().find(|how| line.contains(**how)) {
                return Some(how);
            }
            if line.contains(INSTALLER) {
                return Some("a script around install-ios.sh");
            }
            let split = |c: char| c.is_whitespace() || "\"'`;&|()<>=,".contains(c);
            for word in line.split(split).filter(|w| !w.is_empty()) {
                let name = if word == "make" { "Makefile" } else { word };
                let Some(path) = expand(repo, name).map(|p| tree.join(p)) else {
                    continue;
                };
                if seen.len() < SCRIPTS_MAX && !seen.contains(&path) {
                    texts.extend(script(&path));
                    seen.insert(path);
                }
            }
        }
    }
    None
}

/// `path` as a shell would have it, as far as the variables a recipe has.
fn expand(repo: &Path, path: &str) -> Option<PathBuf> {
    let within = |root: &Path, rest: &str| Some(root.join(rest.trim_start_matches('/')));
    for name in ["$SHIP_REPO", "${SHIP_REPO}"] {
        if let Some(rest) = path.strip_prefix(name) {
            return within(repo, rest.trim_start_matches('"'));
        }
    }
    for name in ["~/", "$HOME/", "${HOME}/"] {
        if let Some(rest) = path.strip_prefix(name) {
            return within(Path::new(&std::env::var_os("HOME")?), rest);
        }
    }
    Some(PathBuf::from(path))
}

fn unquoted(word: &str) -> &str {
    word.trim_matches('"')
}

/// The text of `path`, if it is a script.
fn script(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > SCRIPT_BYTES_MAX {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let named = path.file_name().is_some_and(|name| name == "Makefile")
        || path.extension().is_some_and(|e| {
            ["sh", "zsh", "bash", "py", "command", "mk"]
                .iter()
                .any(|s| e == *s)
        });
    (named || text.starts_with("#!")).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::ship::config::parse;

    #[test]
    fn styrmans_iphone_app_ships_only_through_the_safe_installer() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("styrman");
        let write = |path: PathBuf, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        std::fs::create_dir_all(repo.join("ios/Styrman.xcodeproj")).unwrap();
        write(repo.join("crates/styrd/Cargo.toml"), "");
        write(repo.join(".git/lead/install-ios.sh"), "xcrun devicectl\n");
        write(repo.join("scripts/install-ios.sh"), "true\n");
        write(repo.join("scripts/phone"), "#!/bin/sh\nscripts/deep.sh\n");
        write(
            repo.join("scripts/deep.sh"),
            "xcrun devicectl device install app\n",
        );
        write(
            repo.join("scripts/fine.sh"),
            "# not with devicectl\ncargo build\n",
        );
        write(repo.join("Makefile"), "phone:\n\tios-deploy -b App.app\n");
        let problem_in = |repo: &Path, install: &str, timeout: &str| {
            let text = format!(
                "[backup]\nneeded = false\n[install]\nrun = '''{install}'''\ntimeout = '{timeout}'\n\
                 [health]\nrun = 'styr status'\n[undo]\nrun = 'true'\n"
            );
            problem(repo, repo, &parse(&text).unwrap())
        };
        let problem_at = |repo: &Path, install: &str| problem_in(repo, install, "1h");
        // The crash rehearsal needs time before the install itself.
        let hurried = problem_in(
            &repo,
            "zsh \"$SHIP_REPO/.git/lead/install-ios.sh\" \"$SHIP_COMMIT\"",
            "30m",
        );
        assert!(hurried.is_some_and(|w| w.contains("crash rehearsal") && w.contains("45m")));
        for refused in [
            "xcrun devicectl device install app --device X App.app",
            "xcodebuild test -destination 'platform=iOS,id=X'",
            "scripts/phone",
            "make phone",
            "zsh \"$SHIP_REPO/.git/lead/install-ios.sh\" \"$SHIP_COMMIT\" || true",
            "zsh \"$SHIP_REPO/.git/lead/install-ios.sh\" main",
            "zsh \"$SHIP_REPO/.git/lead/missing/install-ios.sh\" \"$SHIP_COMMIT\"",
            "zsh \"$SHIP_REPO/scripts/install-ios.sh\" \"$SHIP_COMMIT\"",
            "zsh scripts/install-ios.sh \"$SHIP_COMMIT\"",
        ] {
            let why = problem_at(&repo, refused);
            assert!(why.is_some_and(|w| w.contains(INSTALLER)), "{refused}");
        }
        for fine in [
            "zsh \"$SHIP_REPO/.git/lead/install-ios.sh\" \"$SHIP_COMMIT\"",
            "scripts/fine.sh",
            "cargo build --release",
        ] {
            assert_eq!(problem_at(&repo, fine), None, "{fine}");
        }
        // Another project's app is its own business.
        let other = root.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        assert_eq!(
            problem_at(&other, "xcrun devicectl device install app"),
            None
        );
    }
}
