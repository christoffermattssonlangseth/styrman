//! Saved run forms and their wire types. See docs/forms.md.

use crate::ids::{AgentKind, SessionId};
use crate::phone::FolderEntry;
use crate::size::SizeAsk;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const DIRECTORY: &str = ".styrman/forms";
pub const EXAMPLE: &str = include_str!("../../../docs/examples/microscopy-form.toml");
pub type Inputs = BTreeMap<String, String>;

pub fn valid_name(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormRef {
    pub repo: String,
    pub slug: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Form {
    pub reference: FormRef,
    pub title: String,
    pub description: String,
    pub agent: AgentKind,
    pub size: SizeAsk,
    pub worktree: bool,
    pub allow_edit: bool,
    pub fields: Vec<Field>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    Folder,
    Text,
    Number,
    Choice,
    Boolean,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Field {
    pub name: String,
    pub label: String,
    pub kind: FieldKind,
    #[serde(default = "required_by_default")]
    pub required: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "field_default"
    )]
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roots: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
}

fn required_by_default() -> bool {
    true
}

// Accept natural TOML scalar defaults, but keep the wire format and all
// rendered inputs as strings.
fn field_default<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Scalar {
        Text(String),
        Boolean(bool),
        Integer(i64),
        Number(f64),
    }
    Ok(Option::<Scalar>::deserialize(d)?.map(|value| match value {
        Scalar::Text(s) => s,
        Scalar::Boolean(b) => b.to_string(),
        Scalar::Integer(n) => n.to_string(),
        Scalar::Number(n) => n.to_string(),
    }))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FormSubmission {
    pub form: FormRef,
    pub title: String,
    pub inputs: Inputs,
    pub instructions: String,
    pub runner: String,
    pub runner_id: Option<String>,
    pub started_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FormRun {
    pub session: SessionId,
    #[serde(flatten)]
    pub submission: FormSubmission,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FormReview {
    pub form: Form,
    pub accepted: bool,
    pub diff: String,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FormProblem {
    pub repo: String,
    pub slug: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum FormsRequest {
    List,
    Review {
        repo: String,
        slug: Option<String>,
        include_source: bool,
    },
    Accept {
        form: FormRef,
    },
    Preview {
        form: FormRef,
        inputs: Inputs,
    },
    Run {
        form: FormRef,
        inputs: Inputs,
        instructions: Option<String>,
    },
    History {
        form: FormRef,
        before: Option<u64>,
    },
}

/// The phone sends a request id and receives it back, including on errors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PhoneFormRequest {
    List,
    Preview {
        form: FormRef,
        inputs: Inputs,
    },
    Browse {
        form: FormRef,
        field: String,
        path: String,
    },
    Run {
        form: FormRef,
        inputs: Inputs,
        instructions: Option<String>,
    },
    History {
        form: FormRef,
        before: Option<u64>,
    },
    FromSession {
        session: SessionId,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum FormsResponse {
    List {
        forms: Vec<Form>,
    },
    Review {
        reviews: Vec<FormReview>,
        problems: Vec<FormProblem>,
    },
    Accepted,
    Preview {
        instructions: String,
    },
    Browse {
        path: String,
        entries: Vec<FolderEntry>,
    },
    Started {
        session: SessionId,
    },
    History {
        runs: Vec<FormRun>,
        before: Option<u64>,
    },
    FromSession {
        run: Option<Box<FormRun>>,
    },
}
