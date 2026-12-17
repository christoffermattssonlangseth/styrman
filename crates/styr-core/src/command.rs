//! Commands flow the other way: phone → daemon → adapter.

use crate::ids::RequestId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    /// Send a new user prompt (delivered as the adapter's `PromptDelivery` allows).
    SendPrompt {
        text: String,
        /// The phone's id for this message: echoed in `prompt_delivered`,
        /// `prompt_queued`, an `error`, and the agent's `user_message`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// Resolve a batch that might already have reached its agent.
    ReviewPrompt {
        batch: String,
        retry: bool,
    },
    /// Answer a pending permission with one of its `PermissionOption::id`s.
    ResolvePermission {
        request: RequestId,
        option: String,
    },
    /// Stop the current turn, where the agent supports it.
    Interrupt,
    /// Press keys in the agent's terminal (names from `ipc::key_bytes`), to answer
    /// something there that Styrman can't read. Only for sessions in `styr <agent>`.
    PressKeys {
        keys: Vec<String>,
    },
    SetSharing {
        shared: bool,
    },
    /// Switch the agent's permission mode (Claude: "default", "acceptEdits", "plan",
    /// "auto", "bypassPermissions"), as Shift+Tab does in its terminal.
    SetMode {
        mode: String,
    },
    /// Quit the agent (as Ctrl+C would in its terminal) and close the cmux tab if
    /// the phone opened it. Only for sessions running in `styr <agent>`.
    EndSession,
    /// Name the session (empty: back to its own title). Shown on every phone, and
    /// as its cmux tab's title when it runs in `styr <agent>` there.
    Rename {
        name: String,
    },
    /// Restart the agent in its terminal with another model and/or effort, resuming
    /// the same conversation (choices from `ClientMsg::GetModels`). Only while idle,
    /// in `styr <agent>`.
    SetModel {
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        effort: Option<String>,
    },
}
