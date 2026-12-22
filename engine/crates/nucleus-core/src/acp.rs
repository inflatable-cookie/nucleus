//! The local binding exchanged between the service and the ACP client.

pub mod lifecycle;

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// One Inbox board attempt's budget across the native preview calls.
pub const INBOX_PREVIEW_TIMEOUT: Duration = Duration::from_secs(20);

/// Owner-only connection details for one task session.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Binding {
    pub session_id: String,
    pub task_id: String,
    pub endpoint: SocketAddr,
    pub credential: [u8; 32],
    pub command_credential: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch_dir: Option<PathBuf>,
}

/// Owner-only connection details for the service's Inbox on its configured host.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InboxBinding {
    pub session_id: String,
    pub endpoint: SocketAddr,
    pub inbox_credential: [u8; 32],
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum SessionBinding {
    Task(Binding),
    Inbox(InboxBinding),
}

impl SessionBinding {
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Task(binding) => &binding.session_id,
            Self::Inbox(binding) => &binding.session_id,
        }
    }

    #[must_use]
    pub const fn endpoint(&self) -> SocketAddr {
        match self {
            Self::Task(binding) => binding.endpoint,
            Self::Inbox(binding) => binding.endpoint,
        }
    }
}

/// A transient Inbox projection. The planning store owns the actual decision.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxSnapshot {
    pub pending: Vec<InboxForm>,
    #[serde(default)]
    pub replies_ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_run: Option<String>,
}

/// A command confirmation, kept for its native run until the client acknowledges its id.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InboxReceipt {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxForm {
    pub field: String,
    pub question: String,
    pub choices: Vec<InboxChoice>,
    pub offer: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct InboxChoice {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InboxAnswer {
    pub field: String,
    pub option_id: String,
}

/// The same immutable form identity is used in the host's pending request list.
#[must_use]
pub fn inbox_field(project: &str, id: &str) -> String {
    let digest = Sha256::new()
        .chain_update(project.as_bytes())
        .chain_update([0])
        .chain_update(id.as_bytes())
        .finalize();
    format!("nucleus_inbox_{}", hex::encode(digest))
}

#[must_use]
pub fn is_inbox_field(field: &str) -> bool {
    field.strip_prefix("nucleus_inbox_").is_some_and(|digest| {
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

#[must_use]
pub fn session_id(checkout: &Path) -> String {
    format!(
        "nucleus-{}",
        hex::encode(Sha256::digest(checkout.as_os_str().as_encoded_bytes()))
    )
}

/// Whether `checkout` uses the legacy `ns-<task>` (or batch shard `ns-<parent>/s<N>`)
/// folder name rather than a reused-name checkout folder.
#[must_use]
pub fn is_default_task_checkout(checkout: &Path, task_id: &str) -> bool {
    let Some(name) = checkout.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if name.strip_prefix("ns-") == Some(task_id) {
        return true;
    }
    if let Some((parent, shard)) = task_id.rsplit_once("-s")
        && !parent.is_empty()
        && shard.parse::<u8>().is_ok_and(|index| index < 32)
        && name.strip_prefix('s') == Some(shard)
        && checkout
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("ns-"))
            == Some(parent)
    {
        return true;
    }
    false
}

/// Task-scoped ACP session ID. Legacy `ns-` and batch-shard checkouts keep
/// [`session_id`]; reused-name checkouts bind both the path and task ID.
#[must_use]
pub fn task_session_id(checkout: &Path, task_id: &str) -> String {
    if is_default_task_checkout(checkout, task_id) {
        return session_id(checkout);
    }
    let digest = Sha256::new()
        .chain_update(checkout.as_os_str().as_encoded_bytes())
        .chain_update([0])
        .chain_update(task_id.as_bytes())
        .finalize();
    format!("nucleus-{}", hex::encode(digest))
}
