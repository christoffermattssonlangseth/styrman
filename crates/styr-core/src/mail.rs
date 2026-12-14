//! Read-only mail types for local IPC.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Gmail,
    Outlook,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gmail => "gmail",
            Self::Outlook => "outlook",
        }
    }
}

/// Keep the desktop client secret out of debug output for IPC requests.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClientSecret(pub String);

impl std::fmt::Debug for ClientSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum MailRequest {
    AddGmail {
        client_id: String,
        client_secret: ClientSecret,
    },
    AddOutlook {
        client_id: String,
        tenant: String,
        address: String,
    },
    FinishAdd {
        flow: String,
    },
    List,
    Remove {
        account: String,
    },
    Search {
        query: String,
        account: Option<String>,
        limit: usize,
    },
    Read {
        id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub provider: Provider,
    pub address: String,
}

impl Account {
    pub fn id(&self) -> String {
        format!("{}:{}", self.provider.as_str(), self.address)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailNeed {
    pub account: String,
    pub from_name: String,
    pub from_address: String,
    pub subject: String,
    pub received_ms: i64,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailMatch {
    #[serde(default)]
    pub untrusted: bool,
    #[serde(flatten)]
    pub message: MailNeed,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailMessage {
    #[serde(default)]
    pub untrusted: bool,
    #[serde(flatten)]
    pub message: MailNeed,
    pub body: String,
    pub attachments: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MailReply {
    Authorize {
        flow: String,
        url: String,
        code: Option<String>,
    },
    Added {
        account: Account,
    },
    Accounts {
        accounts: Vec<Account>,
    },
    Search {
        messages: Vec<MailMatch>,
    },
    Read {
        message: MailMessage,
    },
}
