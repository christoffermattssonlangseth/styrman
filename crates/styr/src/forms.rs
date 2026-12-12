//! Owner review and command-line access to saved run forms.

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use styr_core::forms::{
    DIRECTORY, EXAMPLE, FormReview, FormsRequest, FormsResponse, Inputs, valid_name,
};
use styr_core::ipc::{Request, Response};

#[derive(Subcommand, Debug)]
pub(crate) enum FormsCmd {
    /// Show a form in this checkout, its acceptance status, and recent runs.
    Show { slug: String },
    /// Review and accept new or changed forms in this checkout.
    Accept {
        slug: Option<String>,
        #[arg(long)]
        yes: bool,
    },
    /// Start a session from an accepted form in this checkout.
    Run {
        slug: String,
        #[arg(long = "set", value_name = "FIELD=VALUE")]
        values: Vec<String>,
        /// Open the rendered instructions in your editor, if the form allows it.
        #[arg(long)]
        edit: bool,
    },
    /// Write a commented example in this checkout.
    New { slug: String },
}

fn call(forms: FormsRequest) -> Result<FormsResponse> {
    let client = super::client().with_timeout(Some(Duration::from_secs(180)));
    match client.call(&Request::Forms { forms })? {
        Response::Forms { forms } => Ok(forms),
        Response::Error { message } => bail!("{message}"),
        response => bail!("unexpected response from styrd: {response:?}"),
    }
}

fn checkout() -> Result<PathBuf> {
    let result = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()?;
    ensure!(result.status.success(), "run this inside a git checkout");
    Ok(PathBuf::from(std::str::from_utf8(&result.stdout)?.trim()).canonicalize()?)
}

fn review(slug: Option<String>, include_source: bool) -> Result<Vec<FormReview>> {
    let repo = checkout()?
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("form paths must be UTF-8"))?;
    let FormsResponse::Review { reviews, problems } = call(FormsRequest::Review {
        repo,
        slug,
        include_source,
    })?
    else {
        bail!("unexpected form review response");
    };
    for problem in problems {
        eprintln!("{}", terminal_safe(&problem.message));
    }
    Ok(reviews)
}

// Configuration and run history can contain terminal control characters.
pub(crate) fn terminal_safe(text: &str) -> String {
    text.chars()
        .flat_map(|ch| {
            if ch.is_control() && !matches!(ch, '\n' | '\t') {
                ch.escape_default().collect::<Vec<_>>()
            } else {
                vec![ch]
            }
        })
        .collect()
}

pub(crate) fn require_accept_terminal(kind: &str) -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "accept {kind} yourself in a terminal"
    );
    Ok(())
}

pub(crate) fn confirm_accept(yes: bool) -> Result<bool> {
    if yes {
        crate::flush_stdout()?;
        return Ok(true);
    }
    print!("Accept? [y/N] ");
    crate::flush_stdout()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn inputs(values: Vec<String>) -> Result<Inputs> {
    let mut inputs = Inputs::new();
    for value in values {
        let (name, value) = value.split_once('=').context("--set needs FIELD=VALUE")?;
        ensure!(valid_name(name), "invalid field name {name:?}");
        ensure!(
            inputs.insert(name.into(), value.into()).is_none(),
            "{name} was set twice"
        );
    }
    Ok(inputs)
}

fn edit_instructions(text: &str) -> Result<String> {
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".into());
    let mut file = tempfile::Builder::new().suffix(".txt").tempfile()?;
    file.write_all(text.as_bytes())?;
    // The local user's editor setting may contain arguments. The filename is
    // passed separately as a positional argument and never interpolated.
    let script = format!("exec {editor} \"$1\"");
    let status = Command::new("sh")
        .args(["-c", &script, "styr forms edit"])
        .arg(file.path())
        .status()?;
    ensure!(
        status.success(),
        "the editor exited without saving instructions"
    );
    Ok(std::fs::read_to_string(file.path())?)
}

pub(crate) fn run(action: Option<FormsCmd>) -> Result<()> {
    match action {
        None => {
            let FormsResponse::List { forms } = call(FormsRequest::List)? else {
                bail!("unexpected forms response");
            };
            if forms.is_empty() {
                println!(
                    "No runnable forms. Use `styr forms new <slug>` in a checkout to create one."
                );
            }
            for form in forms {
                println!(
                    "{}  {}  ({})",
                    form.reference.slug,
                    terminal_safe(&form.title),
                    terminal_safe(&form.reference.repo)
                );
            }
        }
        Some(FormsCmd::New { slug }) => {
            ensure!(
                valid_name(&slug),
                "use a slug of 1–40 letters, digits, hyphens or underscores"
            );
            let repo = checkout()?;
            for dir in [repo.join(".styrman"), repo.join(DIRECTORY)] {
                match std::fs::create_dir(&dir) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.into()),
                }
                ensure!(
                    dir.is_dir() && dir.canonicalize()? == dir,
                    "{} must be a directory inside the checkout",
                    dir.display()
                );
            }
            let path = repo.join(DIRECTORY).join(format!("{slug}.toml"));
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .with_context(|| format!("creating {}", path.display()))?
                .write_all(EXAMPLE.as_bytes())?;
            println!(
                "Wrote {DIRECTORY}/{slug}.toml. Edit it, then use `styr forms accept {slug}`."
            );
        }
        Some(FormsCmd::Show { slug }) => {
            let form = review(Some(slug), true)?
                .pop()
                .context("no valid form to show")?;
            println!("{}", terminal_safe(&form.source));
            if form.accepted {
                println!("Accepted");
            } else {
                println!("Waiting for acceptance\n{}", terminal_safe(&form.diff));
            }
            let FormsResponse::History { runs, before } = call(FormsRequest::History {
                form: form.form.reference,
                before: None,
            })?
            else {
                bail!("unexpected form history response");
            };
            for run in runs {
                println!(
                    "\n{} · {} · {}",
                    run.session,
                    terminal_safe(&run.submission.runner),
                    super::ago(
                        styr_core::event::now_ms().saturating_sub(run.submission.started_ms)
                    )
                );
                for (field, value) in run.submission.inputs {
                    println!("  {field} = {value:?}");
                }
                println!("{}", terminal_safe(&run.submission.instructions));
            }
            if before.is_some() {
                println!("Open the form in the app to browse earlier runs.");
            }
        }
        Some(FormsCmd::Accept { slug, yes }) => {
            require_accept_terminal("forms")?;
            let specific = slug.is_some();
            let pending = review(slug, false)?;
            ensure!(!specific || !pending.is_empty(), "no valid form to accept");
            let mut waiting = false;
            for review in pending.into_iter().filter(|review| !review.accepted) {
                waiting = true;
                let form = review.form.reference;
                println!("{}\n{}", form.slug, terminal_safe(&review.diff));
                if !confirm_accept(yes)? {
                    println!("Not accepted.");
                    continue;
                }
                ensure!(
                    matches!(
                        call(FormsRequest::Accept { form: form.clone() })?,
                        FormsResponse::Accepted
                    ),
                    "unexpected accept response"
                );
                println!("Accepted {}.", form.slug);
            }
            if !waiting {
                println!("No forms waiting for acceptance.");
            }
        }
        Some(FormsCmd::Run { slug, values, edit }) => {
            let values = inputs(values)?;
            let review = review(Some(slug), false)?
                .pop()
                .context("no valid form to run")?;
            ensure!(
                review.accepted,
                "the owner must accept this form before it can run"
            );
            let form = review.form.reference;
            let instructions = if edit {
                ensure!(
                    review.form.allow_edit,
                    "this form doesn't allow editing instructions"
                );
                let FormsResponse::Preview { instructions } = call(FormsRequest::Preview {
                    form: form.clone(),
                    inputs: values.clone(),
                })?
                else {
                    bail!("unexpected form preview response");
                };
                Some(edit_instructions(&instructions)?)
            } else {
                None
            };
            let FormsResponse::Started { session } = call(FormsRequest::Run {
                form,
                inputs: values,
                instructions,
            })?
            else {
                bail!("unexpected form run response");
            };
            println!("Started {session}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn non_terminal_accept_refused_even_with_yes() {
        // Test the actual command paths with redirected stdin and stdout,
        // even when the test runner was launched from a terminal.
        const CHILD: &str = "STYR_TEST_ACCEPT_WITHOUT_TTY";
        if std::env::var_os(CHILD).is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "forms::tests::non_terminal_accept_refused_even_with_yes",
                ])
                .env(CHILD, "1")
                .env("STYR_HOME", home.path())
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }
        for yes in [false, true] {
            let err = run(Some(FormsCmd::Accept { slug: None, yes })).unwrap_err();
            assert_eq!(err.to_string(), "accept forms yourself in a terminal");
            let err = super::super::jobs::run(Some(super::super::jobs::JobsCmd::Accept { yes }))
                .unwrap_err();
            assert_eq!(err.to_string(), "accept jobs yourself in a terminal");
        }
    }

    #[test]
    fn cli_print_macros_use_libtest_capture() {
        const CHILD: &str = "STYR_TEST_CAPTURE_STDOUT";
        const MESSAGE: &str = "CLI output capture sentinel";
        if std::env::var_os(CHILD).is_some() {
            print!("{MESSAGE}");
            println!("{MESSAGE}");
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "forms::tests::cli_print_macros_use_libtest_capture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}"
        );
        assert!(!stdout.contains(MESSAGE), "{stdout}");
    }

    #[test]
    fn run_flags_and_input_pairs() {
        let cli = super::super::Cli::try_parse_from([
            "styr",
            "forms",
            "run",
            "microscopy",
            "--set",
            "name=X=Y",
            "--set",
            "plots=false",
            "--edit",
        ])
        .unwrap();
        let super::super::Cmd::Forms {
            action: Some(FormsCmd::Run { slug, values, edit }),
        } = cli.cmd
        else {
            panic!("expected form run");
        };
        assert_eq!(slug, "microscopy");
        assert!(edit);
        assert_eq!(inputs(values).unwrap()["name"], "X=Y");
        assert!(inputs(vec!["name=1".into(), "name=2".into()]).is_err());
    }
}
