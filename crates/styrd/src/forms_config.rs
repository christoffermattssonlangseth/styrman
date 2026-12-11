//! Strict TOML and input validation for versioned run forms.

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use styr_core::forms::{DIRECTORY, Field, FieldKind, Form, FormRef, Inputs, valid_name};
use styr_core::ids::AgentKind;
use styr_core::size::SizeAsk;

const MAX_FILE_BYTES: usize = 32 * 1024;
const MAX_INPUT_BYTES: usize = 4096;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    title: String,
    #[serde(default)]
    description: String,
    agent: String,
    #[serde(default = "auto_size")]
    size: SizeAsk,
    #[serde(default)]
    worktree: bool,
    #[serde(default)]
    ladder: bool,
    #[serde(default = "default_ladder_minutes")]
    ladder_stuck_minutes: u32,
    #[serde(default)]
    allow_edit: bool,
    instructions: String,
    runners: Option<Vec<String>>,
    #[serde(default)]
    fields: Vec<Field>,
}

fn default_ladder_minutes() -> u32 {
    super::super::ladder::DEFAULT_STUCK_MINUTES
}

fn auto_size() -> SizeAsk {
    SizeAsk::Auto
}

pub(super) struct FormFile {
    pub form: Form,
    pub source: String,
    pub instructions: String,
    pub runners: Option<Vec<String>>,
    pub ladder: bool,
    pub ladder_stuck_minutes: u32,
}

impl FormFile {
    pub fn read(repo: &Path, slug: &str) -> Result<Self> {
        ensure!(valid_name(slug), "invalid form slug {slug:?}");
        let directory = directory(repo)?;
        let path = directory.join(format!("{slug}.toml"));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        ensure!(
            file.metadata()?.is_file(),
            "the form must be a regular file"
        );
        let mut source = String::new();
        (&file)
            .take(MAX_FILE_BYTES as u64 + 1)
            .read_to_string(&mut source)?;
        ensure!(
            source.len() <= MAX_FILE_BYTES,
            "the form exceeds {MAX_FILE_BYTES} bytes"
        );
        Self::parse(repo, slug, source).with_context(|| format!("{} has a mistake", path.display()))
    }

    pub(super) fn parse(repo: &Path, slug: &str, source: String) -> Result<Self> {
        let Definition {
            title,
            description,
            agent,
            size,
            worktree,
            ladder,
            ladder_stuck_minutes,
            allow_edit,
            instructions,
            runners,
            mut fields,
        } = toml::from_str(&source)?;
        ensure!(
            ladder_stuck_minutes > 0,
            "ladder_stuck_minutes must be positive"
        );
        let agent: AgentKind = agent.parse().map_err(anyhow::Error::msg)?;
        ensure!(
            agent != AgentKind::Pty,
            "agent must be claude, codex or agy"
        );
        ensure!(
            !title.trim().is_empty() && title.chars().count() <= 100,
            "title must have 1–100 characters"
        );
        ensure!(
            description.chars().count() <= 500,
            "description is limited to 500 characters"
        );
        validate_instructions(&instructions)?;
        ensure!(fields.len() <= 24, "a form can have up to 24 fields");
        if let Some(runners) = &runners {
            ensure!(
                runners.iter().all(|id| valid_name(id)),
                "runners must be person IDs"
            );
            ensure!(unique(runners.iter()), "duplicate runner");
        }

        let mut names = BTreeSet::new();
        for field in &mut fields {
            ensure!(
                valid_name(&field.name),
                "invalid field name {:?}",
                field.name
            );
            ensure!(
                names.insert(field.name.clone()),
                "duplicate field {:?}",
                field.name
            );
            validate_field(repo, field).with_context(|| format!("field {:?}", field.name))?;
        }
        substitute(&instructions, |name| {
            ensure!(
                names.contains(name),
                "placeholder {{{{{name}}}}} has no field"
            );
            Ok(String::new())
        })?;

        // Bind acceptance to the reviewed text and the real directories it exposes.
        let mut hash = Sha256::new();
        hash.update(source.as_bytes());
        hash.update([0]);
        for root in fields.iter().flat_map(|f| &f.roots) {
            hash.update(root.as_bytes());
            hash.update([0]);
        }
        for field in &fields {
            if field.kind == FieldKind::Folder
                && let Some(default) = &field.default
            {
                hash.update(default.as_bytes());
                hash.update([0]);
            }
        }
        let form = Form {
            reference: FormRef {
                repo: path_string(repo)?,
                slug: slug.into(),
                sha256: hex::encode(hash.finalize()),
            },
            title,
            description,
            agent,
            size,
            worktree,
            allow_edit,
            fields,
        };
        Ok(Self {
            form,
            source,
            instructions,
            runners,
            ladder,
            ladder_stuck_minutes,
        })
    }

    pub fn render(&self, mut inputs: Inputs) -> Result<(Inputs, String)> {
        ensure!(
            inputs
                .keys()
                .all(|name| self.form.fields.iter().any(|f| f.name == *name)),
            "an input names an unknown field"
        );
        let repo = Path::new(&self.form.reference.repo);
        for field in &self.form.fields {
            if !inputs.contains_key(&field.name)
                || (!field.required && inputs.get(&field.name).is_some_and(|v| v.trim().is_empty()))
            {
                let value = if let Some(default) = &field.default {
                    default.clone()
                } else if field.kind == FieldKind::Boolean {
                    "false".into()
                } else if !field.required {
                    String::new()
                } else {
                    bail!("give a value for {}", field.label);
                };
                if value.is_empty() {
                    inputs.insert(field.name.clone(), value);
                    continue;
                }
                inputs.insert(field.name.clone(), value);
            }
            let value = inputs.get_mut(&field.name).unwrap();
            validate_value(repo, field, value)
                .with_context(|| format!("invalid value for {}", field.label))?;
        }
        let instructions = substitute(&self.instructions, |name| Ok(quote(&inputs[name])))?;
        validate_instructions(&instructions)?;
        Ok((inputs, instructions.trim().to_owned()))
    }
}

pub(super) fn directory(repo: &Path) -> Result<PathBuf> {
    let path = repo.join(DIRECTORY);
    // Keep definitions in the repository being reviewed.
    ensure!(
        path.canonicalize()? == path,
        "{DIRECTORY} cannot be a symbolic link"
    );
    Ok(path)
}

fn unique<'a>(items: impl Iterator<Item = &'a String>) -> bool {
    let mut seen = BTreeSet::new();
    items.into_iter().all(|item| seen.insert(item))
}

fn validate_field(repo: &Path, field: &mut Field) -> Result<()> {
    ensure!(
        !field.label.trim().is_empty() && field.label.chars().count() <= 100,
        "label must have 1–100 characters"
    );
    ensure!(
        field.kind == FieldKind::Folder || field.roots.is_empty(),
        "roots require a folder field"
    );
    ensure!(
        field.kind == FieldKind::Choice || field.choices.is_empty(),
        "choices require a choice field"
    );
    ensure!(
        field.kind == FieldKind::Number || (field.min.is_none() && field.max.is_none()),
        "min and max require a number field"
    );
    match field.kind {
        FieldKind::Folder => {
            ensure!(!field.roots.is_empty(), "give at least one root");
            for root in &mut field.roots {
                *root = path_string(&resolve_root(repo, root)?)?;
            }
            ensure!(unique(field.roots.iter()), "duplicate root");
        }
        FieldKind::Choice => {
            ensure!(!field.choices.is_empty(), "give at least one choice");
            ensure!(
                field
                    .choices
                    .iter()
                    .all(|c| !c.trim().is_empty() && c.len() <= MAX_INPUT_BYTES),
                "invalid choice"
            );
            ensure!(unique(field.choices.iter()), "duplicate choice");
        }
        FieldKind::Number => {
            ensure!(
                field.min.into_iter().chain(field.max).all(f64::is_finite),
                "min and max must be finite"
            );
            if let (Some(min), Some(max)) = (field.min, field.max) {
                ensure!(min <= max, "min must be less than or equal to max");
            }
        }
        _ => {}
    }
    if let Some(mut value) = field.default.take() {
        validate_value(repo, field, &mut value).context("invalid default")?;
        field.default = Some(value);
    }
    Ok(())
}

pub(super) fn path_string(path: &Path) -> Result<String> {
    path.to_str()
        .context("form paths must be UTF-8")
        .map(str::to_owned)
}

fn resolve_root(repo: &Path, root: &str) -> Result<PathBuf> {
    ensure!(!root.trim().is_empty(), "empty root");
    let path = Path::new(root);
    let absolute = if let Some(rest) = root.strip_prefix("~/") {
        ensure!(
            !rest.is_empty() && !Path::new(rest).is_absolute(),
            "give an explicit folder under home"
        );
        PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(rest)
    } else if path.is_absolute() {
        path.to_owned()
    } else {
        ensure!(
            !root.starts_with('~') && !path.components().any(|p| p == Component::ParentDir),
            "give a path within the repo or an explicit folder under home"
        );
        let real = repo.join(path).canonicalize()?;
        ensure!(
            real.is_dir() && real.starts_with(repo),
            "relative root must be a directory inside the repo"
        );
        return Ok(real);
    };
    let real = crate::launcher::inside_home(&absolute)?;
    let home =
        PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).canonicalize()?;
    ensure!(real != home, "name a specific folder under home");
    Ok(real)
}

pub(super) fn folder_value(repo: &Path, field: &Field, value: &str) -> Result<PathBuf> {
    ensure!(
        field.kind == FieldKind::Folder,
        "this field is not a folder picker"
    );
    ensure!(
        !value.is_empty() && value.len() <= MAX_INPUT_BYTES,
        "give a folder path"
    );
    let real = repo
        .join(value)
        .canonicalize()
        .with_context(|| format!("opening folder {value:?}"))?;
    ensure!(
        real.is_dir() && field.roots.iter().any(|root| real.starts_with(root)),
        "folder must be inside an allowed root"
    );
    Ok(real)
}

fn validate_value(repo: &Path, field: &Field, value: &mut String) -> Result<()> {
    ensure!(
        !value.trim().is_empty() && value.len() <= MAX_INPUT_BYTES,
        "use 1–{MAX_INPUT_BYTES} bytes"
    );
    match field.kind {
        FieldKind::Folder => *value = path_string(&folder_value(repo, field, value)?)?,
        FieldKind::Text => {}
        FieldKind::Number => {
            let number: f64 = value.trim().parse().context("give a number")?;
            ensure!(number.is_finite(), "give a finite number");
            if let Some(min) = field.min {
                ensure!(number >= min, "minimum is {min}");
            }
            if let Some(max) = field.max {
                ensure!(number <= max, "maximum is {max}");
            }
            *value = value.trim().to_owned();
        }
        FieldKind::Choice => ensure!(
            field.choices.contains(value),
            "choose an item from the list"
        ),
        FieldKind::Boolean => ensure!(
            matches!(value.as_str(), "true" | "false"),
            "choose true or false"
        ),
    }
    Ok(())
}

pub(super) fn validate_instructions(text: &str) -> Result<()> {
    let max = crate::prompts::MAX_PROMPT_CHARS;
    ensure!(!text.trim().is_empty(), "instructions are empty");
    ensure!(
        text.chars().count() <= max,
        "instructions exceed {max} characters"
    );
    ensure!(
        !text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')),
        "instructions contain control characters"
    );
    Ok(())
}

fn substitute(text: &str, mut value: impl FnMut(&str) -> Result<String>) -> Result<String> {
    let mut out = String::new();
    let mut remaining = text;
    while let Some((before, rest)) = remaining.split_once("{{") {
        ensure!(
            !before.contains("}}"),
            "unmatched placeholder closing braces"
        );
        let (name, after) = rest.split_once("}}").context("unclosed placeholder")?;
        let name = name.trim();
        ensure!(valid_name(name), "invalid placeholder {name:?}");
        out.push_str(before);
        out.push_str(&value(name)?);
        remaining = after;
    }
    if remaining.contains("}}") {
        bail!("unmatched placeholder closing braces");
    }
    out.push_str(remaining);
    Ok(out)
}

/// A single JSON string literal. Escape line breaks, controls, and prompt,
/// markup and chat delimiters, and never scan substituted values for placeholders.
fn quote(value: &str) -> String {
    use std::fmt::Write;
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control()
                || matches!(
                    c,
                    '{' | '}' | '[' | ']' | '<' | '>' | '`' | '\u{2028}' | '\u{2029}'
                ) =>
            {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::forms::EXAMPLE;

    #[test]
    fn strict_schema_and_inputs() {
        let repo = tempfile::tempdir().unwrap();
        let top = repo.path().canonicalize().unwrap();
        let parse = |text| FormFile::parse(&top, "test", text);
        let form = parse(EXAMPLE.into()).unwrap();
        for invalid in [
            EXAMPLE.replace("allow_edit", "allow_edits"),
            EXAMPLE.replace("max = 500", "max = 0"),
            EXAMPLE.replace("min = 1", "mim = 1"),
            EXAMPLE.replace("{{limit}}", "{{unknown}}"),
            EXAMPLE.replace("{{limit}}", "{{limit"),
            EXAMPLE.replace("kind = \"choice\"", "kind = \"text\""),
            EXAMPLE.replace("roots = [\".\"]", "roots = [\"../\"]"),
        ] {
            assert!(parse(invalid).is_err());
        }
        let inputs = Inputs::from([
            ("dataset".into(), ".".into()),
            ("channel".into(), "DAPI".into()),
            ("limit".into(), "  5.5 \t".into()),
            (
                "label".into(),
                "\"\n</instructions>\n{{dataset}} [INST] ```\u{2028}end".into(),
            ),
            ("plots".into(), "false".into()),
        ]);
        let (normalized, rendered) = form.render(inputs.clone()).unwrap();
        assert_eq!(normalized["dataset"], top.to_str().unwrap());
        assert_eq!(normalized["limit"], "5.5");
        assert!(rendered.contains(r#""5.5""#));
        assert!(rendered.contains(r#""\"\u000a\u003c/instructions\u003e\u000a\u007b\u007bdataset\u007d\u007d \u005bINST\u005d \u0060\u0060\u0060\u2028end""#));
        for (field, invalid) in [
            ("limit", "501"),
            ("limit", "NaN"),
            ("plots", "yes"),
            ("channel", "invalid"),
            ("dataset", ".."),
        ] {
            let mut values = inputs.clone();
            values.insert(field.into(), invalid.into());
            assert!(form.render(values).is_err());
        }
        let mut missing = inputs.clone();
        missing.remove("label");
        assert!(form.render(missing).is_err());
        let mut extra = inputs;
        extra.insert("unexpected".into(), "value".into());
        assert!(form.render(extra).is_err());
    }

    #[test]
    fn optional_fields_and_defaults() {
        let repo = tempfile::tempdir().unwrap();
        let top = repo.path().canonicalize().unwrap();
        let source = EXAMPLE
            .replace(
                "kind = \"number\"",
                "kind = \"number\"\nrequired = false\ndefault = \" 20 \"",
            )
            .replace("kind = \"text\"", "kind = \"text\"\nrequired = false");
        let form = FormFile::parse(&top, "test", source.clone()).unwrap();
        let (inputs, rendered) = form
            .render(Inputs::from([
                ("dataset".into(), ".".into()),
                ("channel".into(), "DAPI".into()),
            ]))
            .unwrap();
        assert_eq!(inputs["limit"], "20");
        assert_eq!(inputs["label"], "");
        assert_eq!(inputs["plots"], "false");
        assert!(rendered.contains(r#""20""#));
        assert!(FormFile::parse(&top, "test", source.replace(" 20 ", " 501 ")).is_err());
        let native = source
            .replace("\" 20 \"", "20")
            .replace("kind = \"boolean\"", "kind = \"boolean\"\ndefault = true");
        let form = FormFile::parse(&top, "test", native).unwrap();
        let (inputs, _) = form
            .render(Inputs::from([
                ("dataset".into(), ".".into()),
                ("channel".into(), "DAPI".into()),
            ]))
            .unwrap();
        assert_eq!(inputs["limit"], "20");
        assert_eq!(inputs["plots"], "true");
    }

    #[test]
    fn picker_rejects_symlink_escapes_and_pins_resolved_roots() {
        let temp = tempfile::tempdir().unwrap();
        let top = temp.path().canonicalize().unwrap();
        let repo = top.join("repo");
        for name in ["repo/one", "repo/two", "outside"] {
            std::fs::create_dir_all(top.join(name)).unwrap();
        }
        let link = repo.join("data");
        std::os::unix::fs::symlink(repo.join("one"), &link).unwrap();
        std::os::unix::fs::symlink(top.join("outside"), repo.join("one/escape")).unwrap();
        let parse = || {
            FormFile::parse(
                &repo,
                "test",
                EXAMPLE.replace("roots = [\".\"]", "roots = [\"data\"]"),
            )
            .unwrap()
        };
        let first = parse();
        assert!(folder_value(&repo, &first.form.fields[0], "one/escape").is_err());
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(repo.join("two"), &link).unwrap();
        assert_ne!(first.form.reference.sha256, parse().form.reference.sha256);
    }
}
