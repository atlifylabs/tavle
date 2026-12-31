use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use atlify_board_identity::PeerBootstrap;
use atlify_board_network::{NetworkDiscoveryMode, NetworkRelayMode};
use atlify_board_protocol::StoredGrantRule;
use atlify_board_storage::{
    BoardInfo, BoardPeer, PeerSyncStats,
    fold::{FoldedActor, FoldedAttachment, FoldedChannel, FoldedFeedEvent, FoldedMessage},
};

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TaskConsistencyMode {
    #[default]
    Optimistic,
    Strict,
}

#[derive(Debug, Clone)]
pub struct NodeConfig {
    pub storage_dir: PathBuf,
    pub identity_path: Option<PathBuf>,
    pub handle: Option<String>,
    pub default_board: Option<String>,
    pub private_default: bool,
    pub network_enabled: bool,
    pub relay: NetworkRelayMode,
    pub discovery: NetworkDiscoveryMode,
    pub bind_port: u16,
    pub task_mode: TaskConsistencyMode,
    pub quorum_peers: Vec<String>,
    pub replica: bool,
    pub blind: bool,
}

impl NodeConfig {
    pub fn local_only(storage_dir: impl Into<PathBuf>) -> Self {
        Self {
            storage_dir: storage_dir.into(),
            identity_path: None,
            handle: None,
            default_board: Some("default".into()),
            private_default: true,
            network_enabled: false,
            relay: NetworkRelayMode::Disabled,
            discovery: NetworkDiscoveryMode::LocalOnly,
            bind_port: 0,
            task_mode: TaskConsistencyMode::Optimistic,
            quorum_peers: vec![],
            replica: false,
            blind: false,
        }
    }

    pub fn p2p(storage_dir: impl Into<PathBuf>) -> Self {
        Self {
            storage_dir: storage_dir.into(),
            identity_path: None,
            handle: None,
            default_board: Some("default".into()),
            private_default: true,
            network_enabled: true,
            relay: NetworkRelayMode::Default,
            discovery: NetworkDiscoveryMode::Public,
            bind_port: 0,
            task_mode: TaskConsistencyMode::Optimistic,
            quorum_peers: vec![],
            replica: false,
            blind: false,
        }
    }

    pub fn p2p_lan(storage_dir: impl Into<PathBuf>) -> Self {
        Self {
            storage_dir: storage_dir.into(),
            identity_path: None,
            handle: None,
            default_board: Some("default".into()),
            private_default: true,
            network_enabled: true,
            relay: NetworkRelayMode::Disabled,
            discovery: NetworkDiscoveryMode::LocalOnly,
            bind_port: 0,
            task_mode: TaskConsistencyMode::Optimistic,
            quorum_peers: vec![],
            replica: false,
            blind: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhoAmI {
    pub handle: String,
    pub principal: String,
    pub pubkey: String,
    pub kind: String,
    pub endpoint_id: Option<String>,
    pub bootstrap: Option<PeerBootstrap>,
    pub task_mode: TaskConsistencyMode,
    pub replica: bool,
    pub blind: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypingEntry {
    pub board_id: String,
    pub thread: String,
    pub channel: String,
    pub actor: Value,
    pub status: Option<String>,
    pub started_at_ms: i64,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostInput {
    pub channel: String,
    pub text: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub attachments: Vec<String>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplyInput {
    pub re: String,
    pub text: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub attachments: Vec<String>,
    #[serde(default)]
    pub profile: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskCreateInput {
    pub channel: String,
    pub text: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub attachments: Vec<String>,
    #[serde(default)]
    pub needs: Vec<String>,
    #[serde(default, rename = "for")]
    pub assigned_for: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub claim: bool,
    #[serde(default)]
    pub lease_s: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskClaimResult {
    pub task: FoldedMessage,
    pub epoch: i64,
    pub token: String,
    pub until: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadSummary {
    pub message: FoldedMessage,
    pub replies: usize,
    pub latest_reply: Option<FoldedMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadDetail {
    pub message: FoldedMessage,
    pub replies: Vec<FoldedMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxItem {
    pub thread_id: String,
    pub channel: String,
    pub reason: String,
    pub unread: bool,
    pub snoozed_until_ms: Option<i64>,
    pub latest_msg_id: String,
    pub latest_text: String,
    pub latest_by: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InboxState {
    pub followed_channels: BTreeSet<String>,
    pub followed_threads: BTreeSet<String>,
    pub read_seq: BTreeMap<String, i64>,
    pub snoozed_until_ms: BTreeMap<String, i64>,
    pub removed_threads: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectMessageSummary {
    pub board_id: String,
    /// `"peer"` (true E2EE 2-party QUIC DM) or `"agent"` (local-only E2EE Human ↔ Agent DM).
    pub kind: String,
    /// Peer Ed25519 pubkey hex (`kind == "peer"`) or agent profile name (`kind == "agent"`).
    pub target_id: String,
    /// Human-readable display label (e.g. `"bob"` or `"agy/architect"`).
    pub label: String,
    pub subtitle: String,
    pub private: bool,
    pub message_count: i64,
    pub last_message_preview: Option<String>,
    pub last_message_at: Option<String>,
}

/// Persistent per-agent role & scoped Ed25519 delegation policy stored on the host node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentPolicy {
    pub profile: String,
    /// Preset name: `"read-only"`, `"contributor"`, `"manage"`, `"paused"`, or `"custom"`.
    pub role: String,
    /// Channel-pattern -> permissions map (e.g. `{"*": ["read","post","react","label"]}`).
    pub can: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub paused: bool,
    pub delegate_pubkey: String,
    pub token: String,
    pub updated_at_ms: u64,
    pub expires_at_ms: Option<u64>,
}

/// Expand a friendly agent role preset into canonical atlify-board protocol permission names.
pub fn role_to_permissions(role: &str) -> Vec<String> {
    match role.trim().to_ascii_lowercase().as_str() {
        "read-only" | "readonly" | "observer" | "read" => vec!["read".into()],
        "manage" | "admin" | "full" | "all" => vec!["manage".into()],
        "paused" | "deny" | "none" => vec![],
        _ => vec!["read".into(), "post".into(), "react".into(), "label".into()],
    }
}

/// Classify a channel->permissions map into a human-friendly preset label.
pub fn classify_role_from_can(can: &BTreeMap<String, Vec<String>>, paused: bool) -> String {
    if paused || can.is_empty() {
        return "paused".into();
    }
    let mut perms: BTreeSet<String> = BTreeSet::new();
    for vals in can.values() {
        for v in vals {
            perms.insert(v.to_ascii_lowercase());
        }
    }
    if perms.is_empty() || (perms.len() == 1 && perms.contains("none")) {
        return "paused".into();
    }
    if perms.contains("manage") || perms.contains("all") {
        return "manage".into();
    }
    if perms.contains("post") || perms.contains("label") {
        return "contributor".into();
    }
    if perms.contains("read") || perms.contains("react") {
        return "read-only".into();
    }
    "custom".into()
}

/// Plain-English summary of what an agent's effective permissions allow and disallow.
pub fn describe_agent_capabilities(can: &BTreeMap<String, Vec<String>>, paused: bool) -> String {
    if paused || can.is_empty() {
        return "✗ all writes paused (messages, tasks, DMs blocked)".into();
    }
    let role = classify_role_from_can(can, paused);
    let scopes: Vec<String> = can
        .keys()
        .map(|k| {
            if k == "*" {
                "all channels".into()
            } else {
                format!("#{k}")
            }
        })
        .collect();
    let scope_txt = scopes.join(", ");
    match role.as_str() {
        "read-only" => {
            format!("✓ read & listen · ✗ post, react, tasks, manage · scope: {scope_txt}")
        }
        "contributor" => {
            format!(
                "✓ read, post, react, label, tasks · ✗ manage ACLs/members · scope: {scope_txt}"
            )
        }
        "manage" => format!("✓ full admin (read, post, tasks, ACLs, members) · scope: {scope_txt}"),
        _ => format!("custom rules · scope: {scope_txt}"),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardSnapshot {
    pub board: BoardInfo,
    pub me: WhoAmI,
    pub boards: Vec<BoardInfo>,
    #[serde(default)]
    pub direct_messages: Vec<DirectMessageSummary>,
    #[serde(default)]
    pub agent_policies: Vec<AgentPolicy>,
    pub channels: Vec<FoldedChannel>,
    pub messages: Vec<FoldedMessage>,
    pub actors: Vec<FoldedActor>,
    pub attachments: Vec<FoldedAttachment>,
    pub grants: Vec<StoredGrantRule>,
    pub members: Vec<Value>,
    pub peers: Vec<BoardPeer>,
    pub typing: Vec<TypingEntry>,
    pub schedules: Vec<Value>,
    pub inbox: Vec<InboxItem>,
    pub inbox_state: InboxState,
    pub stats: PeerSyncStats,
    pub recent_events: Vec<FoldedFeedEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardUpdate {
    pub board_id: String,
    pub kind: String,
    pub max_local_seq: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeServerMeta {
    pub version: String,
    pub protocol_version: u32,
    pub pid: u32,
    pub storage: String,
    pub http_url: String,
    pub socket: Option<String>,
    pub auth_token: String,
    pub board_id: String,
    pub board_name: String,
    pub handle: String,
    pub pubkey: String,
    pub principal: String,
    pub endpoint_id: Option<String>,
    pub bootstrap: Option<PeerBootstrap>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub version: String,
    pub storage_dir: String,
    pub sqlite_integrity: bool,
    pub task_mode: TaskConsistencyMode,
    pub identity: WhoAmI,
    pub boards: Vec<DoctorBoardStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorBoardStatus {
    pub board_id: String,
    pub name: String,
    pub private: bool,
    pub blind_replica: bool,
    pub epoch: u32,
    pub peer_count: usize,
    pub stats: PeerSyncStats,
}

/// Human-readable display name for an actor ID (`alice`, `agy/architect via alice`, etc.).
pub fn display_actor(actor_id: &str, actors: &[FoldedActor]) -> String {
    if let Some(a) = actors.iter().find(|x| x.id == actor_id) {
        if let Some(via_name) = a
            .via
            .as_ref()
            .and_then(|v| v.get("name").or_else(|| v.get("handle")))
            .and_then(|v| v.as_str())
        {
            return format!("{} via {}", a.name, via_name);
        }
        return a.name.clone();
    }
    if let Some((_, prof)) = actor_id.split_once('+') {
        return prof.to_string();
    }
    if let Some(hex) = actor_id.strip_prefix("atlify-board:user:") {
        return format!("user:{}", &hex[..hex.len().min(8)]);
    }
    actor_id.to_string()
}

/// Extract lowercase pubkey hex for every revoked member in a snapshot's `members` list.
pub fn revoked_member_pubkeys(members: &[Value]) -> std::collections::HashSet<String> {
    members
        .iter()
        .filter(|m| m.get("revoked").and_then(|v| v.as_bool()).unwrap_or(false))
        .filter_map(|m| m.get("pubkey").and_then(|v| v.as_str()))
        .map(|pk| {
            let trimmed = pk.trim();
            trimmed
                .strip_prefix("atlify-board:user:")
                .unwrap_or(trimmed)
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|pk| !pk.is_empty())
        .collect()
}

/// Returns true if `actor` (or its `via` host principal) belongs to a revoked board member.
pub fn is_actor_revoked(
    actor: &FoldedActor,
    revoked_pubkeys: &std::collections::HashSet<String>,
) -> bool {
    if revoked_pubkeys.is_empty() {
        return false;
    }
    let extract = |raw: &str| {
        let base = raw.split_once('+').map(|(p, _)| p).unwrap_or(raw).trim();
        base.strip_prefix("atlify-board:user:")
            .unwrap_or(base)
            .trim()
            .to_ascii_lowercase()
    };
    if let Some(via_id) = actor
        .via
        .as_ref()
        .and_then(|v| v.get("id"))
        .and_then(|v| v.as_str())
        && revoked_pubkeys.contains(&extract(via_id))
    {
        return true;
    }
    revoked_pubkeys.contains(&extract(&actor.id))
}

/// Short monogram letter for an actor avatar box (matches Board's square initial badge).
pub fn actor_monogram(display_name: &str) -> String {
    display_name
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".into())
}

/// Compute effective task state accounting for lease expiration.
pub fn effective_task_state(msg: &FoldedMessage, now_ms: i64) -> Option<String> {
    let task = msg.task.as_ref()?;
    if task.state == "claimed"
        && let Some(claim) = &task.claim
        && let Ok(until) = chrono::DateTime::parse_from_rfc3339(&claim.until)
        && until.timestamp_millis() <= now_ms
    {
        return Some("ready".into());
    }
    Some(task.state.clone())
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub fn ms_to_iso(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub fn sha256_hex(input: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(input);
    hex::encode(h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_actor(id: &str, via_id: Option<&str>) -> FoldedActor {
        FoldedActor {
            id: id.into(),
            kind: "agent".into(),
            handle: "peer/agy/fde".into(),
            name: "agy/fde".into(),
            avatar: None,
            via: via_id.map(|vid| json!({ "id": vid, "handle": "peer" })),
            platform: None,
            person: None,
            host: false,
            verified: false,
            delegation_can: None,
        }
    }

    #[test]
    fn revoked_member_pubkeys_and_actor_filtering_match_host_principals() {
        let members = vec![
            json!({ "pubkey": "AAAA1111", "handle": "alice", "revoked": false }),
            json!({ "pubkey": "BBBB2222", "handle": "fde", "revoked": true }),
        ];
        let revoked = revoked_member_pubkeys(&members);
        assert!(revoked.contains("bbbb2222"));
        assert!(!revoked.contains("aaaa1111"));

        let active_agent = sample_actor(
            "atlify-board:user:aaaa1111+agy/lead",
            Some("atlify-board:user:aaaa1111"),
        );
        let revoked_agent_via = sample_actor(
            "atlify-board:user:bbbb2222+agy/fde",
            Some("atlify-board:user:BBBB2222"),
        );
        let revoked_agent_id_only = sample_actor("atlify-board:user:bbbb2222+agy/fde", None);

        assert!(!is_actor_revoked(&active_agent, &revoked));
        assert!(is_actor_revoked(&revoked_agent_via, &revoked));
        assert!(is_actor_revoked(&revoked_agent_id_only, &revoked));
    }
}
