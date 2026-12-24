//! `.styrman/ship.toml`: how this repository's finished work is landed.

use serde::Deserialize;
use styr_core::checks::parse_duration;
use styr_core::ship::{CONFIG_PATH, ShipRecipeStep, ShipStepKind};

const MAX_COMMANDS: usize = 20;
const MAX_TIMEOUT: u64 = 6 * 3600;

/// A step's commands, run one after another until one fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Commands {
    pub run: Vec<String>,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Recipe {
    /// The branch everything lands on.
    pub into: String,
    /// `None`: the project's own checks (`.styrman/checks.toml`).
    pub checks: Option<Commands>,
    pub backup: Option<Commands>,
    pub install: Commands,
    /// Repeated until it passes or its time is up.
    pub health: Commands,
    pub undo: Commands,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    merge: Merge,
    checks: Option<Step>,
    backup: Option<Step>,
    install: Option<Step>,
    health: Option<Step>,
    undo: Option<Step>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Merge {
    into: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    run: Run,
    timeout: Option<Timeout>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Run {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Timeout {
    Seconds(u64),
    Text(String),
}

impl Step {
    fn commands(self, name: &str, default_secs: u64) -> Result<Commands, String> {
        let run: Vec<String> = match self.run {
            Run::One(run) => vec![run],
            Run::Many(run) => run,
        }
        .into_iter()
        .map(|run| run.trim().to_owned())
        .collect();
        if run.is_empty() || run.iter().any(String::is_empty) {
            return Err(format!("[{name}] has an empty run"));
        }
        if run.len() > MAX_COMMANDS {
            return Err(format!("[{name}] has more than {MAX_COMMANDS} commands"));
        }
        let timeout_secs = match self.timeout {
            None => Some(default_secs),
            Some(Timeout::Seconds(s)) => Some(s),
            Some(Timeout::Text(s)) => parse_duration(&s),
        }
        .filter(|s| (1..=MAX_TIMEOUT).contains(s))
        .ok_or_else(|| {
            format!("[{name}] timeout should be like 600, \"90s\" or \"10m\", at most 6 hours")
        })?;
        Ok(Commands { run, timeout_secs })
    }
}

/// The recipe in `text`, or what's wrong with it. Install, health and undo are
/// required: something that can't be checked or undone isn't shipped by a tap.
pub(crate) fn parse(text: &str) -> Result<Recipe, String> {
    let at = |e: String| format!("{CONFIG_PATH}: {e}");
    let file: File = toml::from_str(text).map_err(|e| at(e.to_string().trim().to_owned()))?;
    let required = |step: Option<Step>, name: &str, secs| {
        step.ok_or_else(|| at(format!("no [{name}] step")))?
            .commands(name, secs)
            .map_err(at)
    };
    let optional = |step: Option<Step>, name: &str, secs| {
        step.map(|s| s.commands(name, secs)).transpose().map_err(at)
    };
    let into = file.merge.into.unwrap_or_else(|| "main".into());
    if !crate::daemon::jobs::config::valid_branch(&into) {
        return Err(at(format!("[merge] into = {into:?} isn't a branch name")));
    }
    Ok(Recipe {
        into,
        checks: optional(file.checks, "checks", 1800)?,
        backup: optional(file.backup, "backup", 600)?,
        install: required(file.install, "install", 1800)?,
        health: required(file.health, "health", 60)?,
        undo: required(file.undo, "undo", 600)?,
    })
}

impl Recipe {
    /// Every step in order, to read before accepting.
    pub(crate) fn shown(&self) -> Vec<ShipRecipeStep> {
        let step = |kind, commands: &Commands| ShipRecipeStep {
            kind,
            commands: commands.run.clone(),
        };
        let mut out = vec![ShipRecipeStep {
            kind: ShipStepKind::Merge,
            commands: vec![format!("Into {}", self.into)],
        }];
        out.push(match &self.checks {
            Some(checks) => step(ShipStepKind::Checks, checks),
            None => ShipRecipeStep {
                kind: ShipStepKind::Checks,
                commands: vec!["The project's own checks".into()],
            },
        });
        out.extend(self.backup.as_ref().map(|b| step(ShipStepKind::Backup, b)));
        out.push(step(ShipStepKind::Install, &self.install));
        out.push(step(ShipStepKind::Health, &self.health));
        out.push(step(ShipStepKind::Undo, &self.undo));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL: &str = "[install]\nrun = 'a'\n[health]\nrun = 'b'\n[undo]\nrun = 'c'\n";

    #[test]
    fn reads_a_recipe_with_defaults() {
        let r = parse(SMALL).unwrap();
        assert_eq!(
            (r.into.as_str(), &r.checks, &r.backup),
            ("main", &None, &None)
        );
        assert_eq!((r.install.timeout_secs, r.health.timeout_secs), (1800, 60));
        let kinds: Vec<_> = r.shown().iter().map(|s| s.kind.as_str()).collect();
        assert_eq!(kinds, ["merge", "checks", "install", "health", "undo"]);

        let full = format!(
            "[merge]\ninto = 'release'\n[checks]\nrun = ['x', 'y']\ntimeout = '20m'\n[backup]\nrun = 'z'\ntimeout = 5\n{SMALL}"
        );
        let r = parse(&full).unwrap();
        assert_eq!(r.into, "release");
        let checks = r.checks.unwrap();
        assert_eq!((checks.run.len(), checks.timeout_secs), (2, 1200));
        assert_eq!(r.backup.unwrap().timeout_secs, 5);
    }

    #[test]
    fn says_what_is_wrong() {
        for (text, says) in [
            ("", "no [install] step"),
            (
                "[install]\nrun = 'a'\n[health]\nrun = 'b'\n",
                "no [undo] step",
            ),
            (
                "[install]\nrun = 'a'\n[undo]\nrun = 'b'\n",
                "no [health] step",
            ),
            (
                &format!("{SMALL}[deploy]\nrun = 'x'\n"),
                "unknown field `deploy`",
            ),
            (&format!("{SMALL}retry = 3\n"), "unknown field `retry`"),
            (
                &format!("{SMALL}[backup]\nrun = ' '\n"),
                "[backup] has an empty run",
            ),
            (
                &format!("{SMALL}[backup]\nrun = 'x'\ntimeout = 'soon'\n"),
                "[backup] timeout",
            ),
            (
                &format!("{SMALL}[merge]\ninto = '--force'\n"),
                "isn't a branch name",
            ),
        ] {
            let error = parse(text).unwrap_err();
            assert!(
                error.contains(says) && error.contains(CONFIG_PATH),
                "{error}"
            );
        }
    }

    #[test]
    fn the_example_file_parses() {
        let text = include_str!("../../../../examples/ship.toml");
        let recipe = parse(text).unwrap();
        assert!(recipe.backup.is_some());
        // It must never touch what is really installed.
        for step in recipe.shown() {
            for command in step.commands {
                assert!(!command.contains(".cargo/bin"), "{command}");
                assert!(!command.contains("styr service"), "{command}");
                assert!(!command.contains("claude-lead"), "{command}");
            }
        }
    }
}
