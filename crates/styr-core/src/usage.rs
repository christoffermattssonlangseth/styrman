use crate::ids::{AgentKind, SessionId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartChoice {
    Wait,
    Substitute,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartState {
    Asking,
    Waiting,
    Ready,
    Launching,
    Started,
    Canceled,
    Failed,
}

impl StartState {
    pub fn pending(self) -> bool {
        matches!(self, Self::Asking | Self::Waiting | Self::Ready)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedStart {
    pub id: String,
    pub title: String,
    pub agent: AgentKind,
    pub substitute: Option<AgentKind>,
    pub reset_ms: Option<i64>,
    pub deadline_ms: Option<i64>,
    pub state: StartState,
    pub suggested: StartChoice,
    pub reason: String,
    pub note: Option<String>,
    pub session: Option<SessionId>,
}
