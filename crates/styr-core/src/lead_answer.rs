//! Kapten answers the crew's questions first (`styr answer`): a helper's question
//! goes to its live Lead for two minutes before the owner is pushed. The Lead's
//! answer waits a short while, so the owner can undo it, before the helper gets it.

use crate::event::TimestampMs;
use serde::{Deserialize, Serialize};

/// The Lead's answer as the helper's session shows it while the owner can still
/// undo it (`SessionSummary::lead_answer`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeadAnswerShown {
    pub id: String,
    /// The Lead's name ("Kapten", "Lead", …).
    pub lead_name: String,
    pub question: String,
    pub answer: String,
    /// The helper gets the answer then, unless the owner undoes it first.
    pub undo_until_ms: TimestampMs,
}
