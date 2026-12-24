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
    /// The backup and then what proves it can be restored. `None`: the recipe
    /// says its install changes no data.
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
    backup: Option<Backup>,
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
#[serde(deny_unknown_fields)]
struct Backup {
    /// `false`: the install changes no data, so there is nothing to put back.
    needed: Option<bool>,
    run: Option<Run>,
    /// Fails unless what `run` made can be restored.
    verify: Option<Run>,
    timeout: Option<Timeout>,
}

impl Backup {
    fn commands(self, default_secs: u64) -> Result<Option<Commands>, String> {
        match (self.needed, self.run, self.verify, self.timeout) {
            (Some(false), None, None, None) => Ok(None),
            (Some(false), ..) => Err("[backup] has needed = false and something to run".into()),
            (_, Some(run), Some(verify), timeout) => {
                let mut backup = Step { run, timeout }.commands("backup", default_secs)?;
                let verify = Step {
                    run: verify,
                    timeout: None,
                };
                backup.run.extend(verify.commands("backup", 1)?.run);
                Ok(Some(backup))
            }
            _ => Err(
                "[backup] needs run and verify, or needed = false if the install changes \
                 no data"
                    .into(),
            ),
        }
    }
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

/// The recipe in `text`, or what's wrong with it. Backup, install, health and undo
/// are required: something that can't be checked or undone isn't shipped by a tap.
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
        backup: file
            .backup
            .ok_or_else(|| {
                at(
                    "no [backup] step. Say needed = false in it if the install changes no data"
                        .into(),
                )
            })?
            .commands(600)
            .map_err(at)?,
        install: required(file.install, "install", 1800)?,
        health: required(file.health, "health", 60)?,
        undo: required(file.undo, "undo", 600)?,
    })
}

impl Recipe {
    /// Every command, with the step it is in.
    pub(crate) fn commands(&self) -> impl Iterator<Item = (ShipStepKind, &str)> {
        [
            (ShipStepKind::Checks, self.checks.as_ref()),
            (ShipStepKind::Backup, self.backup.as_ref()),
            (ShipStepKind::Install, Some(&self.install)),
            (ShipStepKind::Health, Some(&self.health)),
            (ShipStepKind::Undo, Some(&self.undo)),
        ]
        .into_iter()
        .flat_map(|(kind, step)| step.into_iter().map(move |s| (kind, s)))
        .flat_map(|(kind, step)| step.run.iter().map(move |run| (kind, run.as_str())))
    }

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
        out.push(match &self.backup {
            Some(backup) => step(ShipStepKind::Backup, backup),
            None => ShipRecipeStep {
                kind: ShipStepKind::Backup,
                commands: vec!["None: the recipe says the install changes no data".into()],
            },
        });
        out.push(step(ShipStepKind::Install, &self.install));
        out.push(step(ShipStepKind::Health, &self.health));
        out.push(step(ShipStepKind::Undo, &self.undo));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEPS: &str = "[install]\nrun = 'a'\n[health]\nrun = 'b'\n[undo]\nrun = 'c'\n";
    const SMALL: &str =
        "[backup]\nneeded = false\n[install]\nrun = 'a'\n[health]\nrun = 'b'\n[undo]\nrun = 'c'\n";

    #[test]
    fn reads_a_recipe_with_defaults() {
        let r = parse(SMALL).unwrap();
        assert_eq!(
            (r.into.as_str(), &r.checks, &r.backup),
            ("main", &None, &None)
        );
        assert_eq!((r.install.timeout_secs, r.health.timeout_secs), (1800, 60));
        let kinds: Vec<_> = r.shown().iter().map(|s| s.kind.as_str()).collect();
        assert_eq!(
            kinds,
            ["merge", "checks", "backup", "install", "health", "undo"]
        );

        let full = format!(
            "[merge]\ninto = 'release'\n[checks]\nrun = ['x', 'y']\ntimeout = '20m'\n[backup]\nrun = 'z'\nverify = 'v'\ntimeout = 5\n{STEPS}"
        );
        let r = parse(&full).unwrap();
        assert_eq!(r.into, "release");
        let checks = r.checks.unwrap();
        assert_eq!((checks.run.len(), checks.timeout_secs), (2, 1200));
        let backup = r.backup.unwrap();
        assert_eq!(
            (backup.run, backup.timeout_secs),
            (vec!["z".to_owned(), "v".to_owned()], 5)
        );
    }

    #[test]
    fn says_what_is_wrong() {
        for (text, says) in [
            ("[backup]\nneeded = false\n", "no [install] step"),
            (
                "[backup]\nneeded = false\n[install]\nrun = 'a'\n[health]\nrun = 'b'\n",
                "no [undo] step",
            ),
            (
                "[backup]\nneeded = false\n[install]\nrun = 'a'\n[undo]\nrun = 'b'\n",
                "no [health] step",
            ),
            (
                &format!("{SMALL}[deploy]\nrun = 'x'\n"),
                "unknown field `deploy`",
            ),
            (&format!("{SMALL}retry = 3\n"), "unknown field `retry`"),
            (
                &format!("{STEPS}[backup]\nrun = ' '\nverify = 'v'\n"),
                "[backup] has an empty run",
            ),
            (
                &format!("{STEPS}[backup]\nrun = 'x'\nverify = 'v'\ntimeout = 'soon'\n"),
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

    /// A tap never installs over data nobody can put back, unless the recipe the
    /// owner accepts says there is none.
    #[test]
    fn a_backup_must_be_verified_or_declared_unneeded() {
        for (backup, says) in [
            ("", "no [backup] step"),
            ("[backup]\n", "needs run and verify"),
            ("[backup]\nrun = 'x'\n", "needs run and verify"),
            ("[backup]\nneeded = true\n", "needs run and verify"),
            ("[backup]\nneeded = false\nrun = 'x'\n", "something to run"),
        ] {
            let error = parse(&format!("{backup}{STEPS}")).unwrap_err();
            assert!(error.contains(says), "{error}");
        }
        let shown = parse(SMALL).unwrap().shown();
        assert!(shown[2].commands[0].contains("changes no data"));
    }

    #[test]
    fn the_guides_example_parses() {
        let guide = include_str!("../../../../docs/guide.md");
        let ship = &guide[guide.find("## Ship it").unwrap()..];
        let example = ship.split("```toml").nth(1).unwrap();
        let recipe = parse(example.split("```").next().unwrap()).unwrap();
        let backup = recipe.backup.unwrap().run.join("\n");
        // A copy of the file alone misses what is still in the write-ahead log.
        assert!(backup.contains(".backup") && backup.contains("integrity_check"));
        assert!(!backup.contains("cp "), "{backup}");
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
                assert!(!command.contains("devicectl"), "{command}");
                assert!(!command.contains("install-ios"), "{command}");
            }
        }
    }
}
