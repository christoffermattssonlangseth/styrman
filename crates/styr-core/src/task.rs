//! Folder-backed human tasks. Swipe keeps the original deck wire format.
use crate::{
    deck::{DeckLabels, DeckState, ItemSpec},
    team::InboxClaim,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskType {
    Swipe,
    Pick,
    Compare,
    Form,
    Approve,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum TaskRoute {
    #[default]
    Me,
    Person(String),
    Team(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskOptions {
    #[serde(rename = "type")]
    pub kind: TaskType,
    #[serde(default)]
    pub route: TaskRoute,
    pub due_ms: Option<i64>,
    pub notify: Option<crate::ids::SessionId>,
    /// The returned task this one replaces (`styr task … --replaces <id>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
}

/// Longest reason for returning a task, in characters.
pub const MAX_RETURN_REASON: usize = 500;

/// A task sent back to the agent that posted it. Its state is `cancelled`, so
/// apps and tools that don't know this field see an ordinary closed task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskReturn {
    pub reason: String,
    /// The name of the person (or device) that returned it.
    pub by: String,
    pub at_ms: i64,
}

/// The returned task a replacement answers, and why it was returned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRevision {
    pub id: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSummary {
    pub id: String,
    pub title: String,
    pub source: String,
    pub state: DeckState,
    pub answered: usize,
    pub total: usize,
    pub created_ms: i64,
    #[serde(rename = "type")]
    pub kind: TaskType,
    pub route: TaskRoute,
    pub due_ms: Option<i64>,
    pub claim: Option<InboxClaim>,
    pub labels: Option<DeckLabels>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    /// Whether this viewer can share it by browser link (a card deck, and they
    /// own the Mac). `None` from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shareable: Option<bool>,
    /// Whether a browser link reaches it now (its own link or a team page).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared: Option<bool>,
    /// Whether this viewer can return it for revision now. Left out when not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returnable: Option<bool>,
    /// Set once it was returned for revision (`state` is `cancelled`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returned: Option<TaskReturn>,
    /// The task that replaced this returned one, if this viewer can see it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successor: Option<String>,
    /// The returned task this one replaces, if this viewer can see it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revises: Option<TaskRevision>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionSpec {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub image: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldSpec {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub required: bool,
    #[serde(flatten)]
    pub kind: FieldKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FieldKind {
    Text,
    Number,
    YesNo,
    Choice { options: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskItem {
    pub id: String,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(flatten)]
    pub content: TaskContent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TaskContent {
    Swipe {
        image: String,
        #[serde(default)]
        context: Option<String>,
        #[serde(default)]
        channel: Option<String>,
        #[serde(default)]
        sample: Option<String>,
    },
    Pick {
        options: Vec<OptionSpec>,
        #[serde(default)]
        multiple: bool,
    },
    Compare {
        a: OptionSpec,
        b: OptionSpec,
    },
    Form {
        fields: Vec<FieldSpec>,
    },
    Approve {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<ResultRef>,
    },
}

/// A specific immutable version of a saved result package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultRef {
    pub id: String,
    pub version: u32,
}

impl From<ItemSpec> for TaskItem {
    fn from(i: ItemSpec) -> Self {
        Self {
            id: i.id,
            prompt: None,
            content: TaskContent::Swipe {
                image: i.image,
                context: i.context,
                channel: i.channel,
                sample: i.sample,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDetail {
    #[serde(flatten)]
    pub summary: TaskSummary,
    pub items: Vec<TaskItem>,
    pub answers: std::collections::HashMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAnswer {
    pub id: String,
    /// null undoes an answer. Swipe uses its existing label string.
    pub answer: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAnswerLine {
    #[serde(flatten)]
    pub answer: TaskAnswer,
    pub at: String,
    pub by: String,
}
