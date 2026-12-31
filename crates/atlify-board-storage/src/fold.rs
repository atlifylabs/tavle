use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use atlify_board_identity::{InviteTicket, keys::KeyRotationProof};
use atlify_board_protocol::{
    BoardAuthState, MemberRecord, RevocationPolicy, SignedEvent, StoredGrantRule,
    check_event_authorization, message_id_from_event_id,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoldedChannel {
    pub path: String,
    pub last_seq: i64,
    pub message_count: i64,
    pub thread_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoldedActor {
    pub id: String,
    pub kind: String,
    pub handle: String,
    pub name: String,
    pub avatar: Option<String>,
    pub via: Option<Value>,
    pub platform: Option<String>,
    pub person: Option<String>,
    pub host: bool,
    pub verified: bool,
    #[serde(default)]
    pub delegation_can: Option<BTreeMap<String, Vec<String>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoldedAttachment {
    pub id: String,
    pub blake3_hash: String,
    pub name: String,
    pub mime_type: String,
    pub size: i64,
    pub uploaded_by: Option<String>,
    pub blob_key_hex: Option<String>,
    pub blob_nonce_hex: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoldedTask {
    pub state: String,
    pub owner: String,
    pub by: String,
    #[serde(rename = "for")]
    pub assigned_for: Option<String>,
    pub assigned_by: Option<Value>,
    pub needs: Vec<String>,
    pub needs_by: Option<Value>,
    pub epoch: i64,
    pub claim: Option<FoldedTaskClaim>,
    pub blocked: Option<FoldedTaskBlocked>,
    pub result: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoldedTaskClaim {
    pub actor: String,
    pub until: String,
    pub token_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoldedTaskBlocked {
    pub kind: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoldedMessage {
    pub msg_id: String,
    pub event_id: String,
    pub channel: String,
    pub text: String,
    pub re: Option<String>,
    pub reply_to: Option<String>,
    pub thread_key: String,
    pub labels: BTreeMap<String, String>,
    pub reactions: BTreeMap<String, Vec<String>>,
    pub by_actor: String,
    pub by_principal: String,
    pub by_profile: Option<String>,
    pub no_sync: bool,
    pub origin: Option<Value>,
    pub from_sync: Option<String>,
    pub created_at: String,
    pub edited_at: Option<String>,
    pub deleted: bool,
    pub undelivered: BTreeMap<String, String>,
    pub attachments: Vec<Value>,
    pub links: Vec<Value>,
    pub schedule: Option<Value>,
    pub task: Option<FoldedTask>,
    pub blind: bool,
    pub platform_text: bool,
    pub client_id: Option<String>,
    pub imported_by: Option<String>,
    pub version: i64,
    pub revision: i64,
    pub topo_rank: i64,
    pub local_seq: i64,
    pub last_activity_rank: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoldedSchema {
    pub id: String,
    pub name: String,
    pub version: i64,
    pub description: Option<String>,
    pub schema: Value,
    pub by: String,
    pub at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoldedSyncThread {
    pub thread_key: String,
    pub root_msg_id: String,
    pub channel: String,
    pub targets: Vec<String>,
    pub external: BTreeMap<String, String>,
    pub kinds: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoldedSyncCopy {
    pub msg_id: String,
    pub target: String,
    pub external_thread: String,
    pub external_message: String,
    pub files: Option<Value>,
    pub synced_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoldedFeedEvent {
    pub local_seq: i64,
    pub event_id: String,
    pub event_type: String,
    pub created_at: String,
    pub msg_id: Option<String>,
    pub channel: Option<String>,
    pub payload: Value,
    pub by_actor: Option<String>,
    pub before_msg: Option<FoldedMessage>,
    pub after_msg: Option<FoldedMessage>,
}

#[derive(Debug, Clone, Default)]
pub struct MaterializedBoard {
    pub auth: BoardAuthState,
    pub channels: BTreeMap<String, FoldedChannel>,
    pub channel_renames: Vec<(String, String, i64)>,
    pub messages: BTreeMap<String, FoldedMessage>,
    pub actors: BTreeMap<String, FoldedActor>,
    pub attachments: BTreeMap<String, FoldedAttachment>,
    pub schemas: BTreeMap<String, FoldedSchema>,
    pub schedules: BTreeMap<String, Value>,
    pub sync_threads: BTreeMap<String, FoldedSyncThread>,
    pub sync_copies: BTreeMap<(String, String), FoldedSyncCopy>,
    pub batches: BTreeMap<(String, String), (String, Vec<String>)>,
    pub feed_events: Vec<FoldedFeedEvent>,
    pub rejected_event_ids: BTreeSet<String>,
}

pub struct InputEvent {
    pub event: SignedEvent,
    pub local_seq: i64,
}

/// Deterministic Kahn's algorithm with min-heap ordered by `(hlc_wall_ms, hlc_logical, event_id)`.
/// Strictly respects causal parent-before-child ordering and converges identically on all replicas.
pub fn topological_sort_events(events: &[InputEvent]) -> Vec<usize> {
    let n = events.len();
    let mut id_to_idx: HashMap<&str, usize> = HashMap::with_capacity(n);
    for (i, item) in events.iter().enumerate() {
        id_to_idx.insert(item.event.id.as_str(), i);
    }

    let mut in_degree = vec![0usize; n];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];

    for (i, item) in events.iter().enumerate() {
        for p in &item.event.body.parents {
            if let Some(&pi) = id_to_idx.get(p.as_str()) {
                children[pi].push(i);
                in_degree[i] += 1;
            }
        }
    }

    // Min-heap keyed by (hlc_wall_ms, hlc_logical, event_id, idx)
    let mut heap: BinaryHeap<Reverse<(u64, u32, String, usize)>> = BinaryHeap::new();
    for (i, &deg) in in_degree.iter().enumerate() {
        if deg == 0 {
            let e = &events[i].event;
            heap.push(Reverse((
                e.body.hlc.wall_ms,
                e.body.hlc.logical,
                e.id.clone(),
                i,
            )));
        }
    }

    let mut order = Vec::with_capacity(n);
    while let Some(Reverse((_, _, _, idx))) = heap.pop() {
        order.push(idx);
        for &child in &children[idx] {
            in_degree[child] -= 1;
            if in_degree[child] == 0 {
                let e = &events[child].event;
                heap.push(Reverse((
                    e.body.hlc.wall_ms,
                    e.body.hlc.logical,
                    e.id.clone(),
                    child,
                )));
            }
        }
    }
    order
}

/// Compute transitive causal ancestor sets (indexed by position in `events`) for revocation checks.
fn compute_ancestors(events: &[InputEvent], topo_order: &[usize]) -> Vec<HashSet<usize>> {
    let n = events.len();
    let mut id_to_idx: HashMap<&str, usize> = HashMap::with_capacity(n);
    for (i, item) in events.iter().enumerate() {
        id_to_idx.insert(item.event.id.as_str(), i);
    }
    let mut ancestors: Vec<HashSet<usize>> = vec![HashSet::new(); n];
    for &idx in topo_order {
        let mut set = HashSet::new();
        for p in &events[idx].event.body.parents {
            if let Some(&pi) = id_to_idx.get(p.as_str()) {
                set.insert(pi);
                for &anc in &ancestors[pi] {
                    set.insert(anc);
                }
            }
        }
        ancestors[idx] = set;
    }
    ancestors
}

/// Starting default grants matching upstream `@vercel/board` (`g1`, `g2`, `g3`).
pub fn starting_grants() -> BTreeMap<String, StoredGrantRule> {
    let mut grants = BTreeMap::new();
    grants.insert(
        "g1".into(),
        StoredGrantRule {
            id: "g1".into(),
            principals: vec![json!({ "kind": "all-users" })],
            can: BTreeMap::from([("*".into(), json!("all"))]),
            by: None,
            at: None,
        },
    );
    grants.insert(
        "g2".into(),
        StoredGrantRule {
            id: "g2".into(),
            principals: vec![json!({
                "kind": "all-projects",
                "environments": ["production", "preview", "development"]
            })],
            can: BTreeMap::from([(
                "*".into(),
                json!(["read", "post", "react", "label", "sync"]),
            )]),
            by: None,
            at: None,
        },
    );
    grants.insert(
        "g3".into(),
        StoredGrantRule {
            id: "g3".into(),
            principals: vec![json!({ "kind": "all-apps" })],
            can: BTreeMap::from([("*".into(), json!(["read", "post", "react", "label"]))]),
            by: None,
            at: None,
        },
    );
    grants
}

pub fn materialize_events(
    board_id: &str,
    default_revocation_policy: RevocationPolicy,
    events: &[InputEvent],
) -> MaterializedBoard {
    materialize_events_with_options(board_id, default_revocation_policy, events, true)
}

pub fn materialize_events_with_options(
    board_id: &str,
    default_revocation_policy: RevocationPolicy,
    events: &[InputEvent],
    verify_sigs: bool,
) -> MaterializedBoard {
    let topo = topological_sort_events(events);

    let mut mat = MaterializedBoard::default();
    mat.auth.board_id = board_id.to_string();
    mat.auth.revocation_policy = default_revocation_policy;
    mat.auth.grants = starting_grants();

    // Only compute the O(V*E) ancestor graph and revocation pre-pass when a revocation event exists!
    let has_revocations = events
        .iter()
        .any(|item| item.event.body.event_type == "member.revoked");
    let mut revoked_events_by_member: HashMap<String, Vec<usize>> = HashMap::new();
    let mut policy = default_revocation_policy;
    let ancestors = if has_revocations {
        let anc = compute_ancestors(events, &topo);
        let mut pre_auth = mat.auth.clone();
        for &idx in &topo {
            let ev = &events[idx].event;
            if verify_sigs && ev.verify_cryptography().is_err() {
                continue;
            }
            if ev.body.event_type == "board.created" {
                apply_board_created_auth(&mut pre_auth, ev);
                policy = pre_auth.revocation_policy;
                continue;
            }
            if check_event_authorization(&pre_auth, ev, None).is_err() {
                continue;
            }
            apply_auth_mutation(&mut pre_auth, ev);
            if ev.body.event_type == "member.revoked"
                && let Some(target) = ev.body.payload.get("pubkey").and_then(|v| v.as_str())
            {
                revoked_events_by_member
                    .entry(target.to_ascii_lowercase())
                    .or_default()
                    .push(idx);
            }
        }
        Some(anc)
    } else {
        None
    };

    // Main deterministic fold pass.
    for (rank_usize, &idx) in topo.iter().enumerate() {
        let rank = (rank_usize as i64) + 1;
        let item = &events[idx];
        let ev = &item.event;
        if verify_sigs && ev.verify_cryptography().is_err() {
            mat.rejected_event_ids.insert(ev.id.clone());
            continue;
        }

        // StrictDrop revocation check: if principal was validly revoked at rev_idx, and this event
        // is NOT a causal ancestor of rev_idx, drop it!
        if policy == RevocationPolicy::StrictDrop
            && ev.body.event_type != "board.created"
            && let Some(anc) = &ancestors
        {
            let canon_pk = mat.auth.canonical_pubkey(&ev.body.principal).to_string();
            if let Some(rev_indices) = revoked_events_by_member.get(&canon_pk) {
                let dropped = rev_indices
                    .iter()
                    .any(|&rev_idx| idx != rev_idx && !anc[rev_idx].contains(&idx));
                if dropped {
                    mat.rejected_event_ids.insert(ev.id.clone());
                    continue;
                }
            }
        }

        // Resolve target channel (for replies/edits/reactions/labels/tasks, inherit target message's current channel).
        let target_channel = resolve_target_channel(&mat, ev);
        if check_event_authorization(&mat.auth, ev, target_channel.as_deref()).is_err() {
            mat.rejected_event_ids.insert(ev.id.clone());
            continue;
        }

        fold_one(&mut mat, ev, rank, item.local_seq);
        if let (Some(del), Some(prof)) = (&ev.body.delegation, &ev.body.profile) {
            let aid = format!("atlify-board:user:{}+{prof}", ev.body.principal);
            if let Some(a) = mat.actors.get_mut(&aid) {
                a.delegation_can = Some(del.can.clone());
            }
        }
    }

    // Recompute thread/message counts per channel cleanly.
    for ch in mat.channels.values_mut() {
        ch.message_count = 0;
        ch.thread_count = 0;
        ch.last_seq = 0;
    }
    for msg in mat.messages.values() {
        let entry = mat
            .channels
            .entry(msg.channel.clone())
            .or_insert_with(|| FoldedChannel {
                path: msg.channel.clone(),
                last_seq: 0,
                message_count: 0,
                thread_count: 0,
            });
        entry.message_count += 1;
        if msg.re.is_none() {
            entry.thread_count += 1;
        }
        if msg.local_seq > entry.last_seq {
            entry.last_seq = msg.local_seq;
        }
    }

    // Sort feed events by local_seq so /events?after=seq_N never skips late-arriving events!
    mat.feed_events.sort_by_key(|f| f.local_seq);
    mat
}

fn resolve_target_channel(mat: &MaterializedBoard, ev: &SignedEvent) -> Option<String> {
    if let Some(ch) = ev.body.payload.get("channel").and_then(|v| v.as_str()) {
        return Some(ch.to_string());
    }
    if let Some(re) = ev.body.payload.get("re").and_then(|v| v.as_str())
        && let Some(m) = mat.messages.get(re)
    {
        return Some(m.channel.clone());
    }
    if let Some(id) = ev.body.payload.get("id").and_then(|v| v.as_str())
        && let Some(m) = mat.messages.get(id)
    {
        return Some(m.channel.clone());
    }
    if let Some(from) = ev.body.payload.get("from").and_then(|v| v.as_str())
        && ev.body.event_type == "channel.renamed"
    {
        return Some(from.to_string());
    }
    None
}

fn apply_board_created_auth(auth: &mut BoardAuthState, ev: &SignedEvent) {
    auth.board_id = ev.body.board.clone();
    auth.creator_pubkey = ev.body.principal.to_ascii_lowercase();
    auth.private = ev
        .body
        .payload
        .get("private")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if let Some(pol) = ev
        .body
        .payload
        .get("revocation_policy")
        .and_then(|v| v.as_str())
    {
        auth.revocation_policy = match pol {
            "causal_only" => RevocationPolicy::CausalOnly,
            _ => RevocationPolicy::StrictDrop,
        };
    }
    let handle = ev
        .body
        .payload
        .get("creator_handle")
        .and_then(|v| v.as_str())
        .unwrap_or("owner")
        .to_string();
    auth.members.insert(
        auth.creator_pubkey.clone(),
        MemberRecord {
            pubkey: auth.creator_pubkey.clone(),
            handle,
            invited_by: None,
            joined_at_event: ev.id.clone(),
            initial_can: BTreeMap::from([("*".into(), vec!["all".into()])]),
            revoked: false,
            revoked_at_event: None,
        },
    );
}

fn apply_auth_mutation(auth: &mut BoardAuthState, ev: &SignedEvent) {
    match ev.body.event_type.as_str() {
        "member.joined" => {
            let pk = ev.body.principal.to_ascii_lowercase();
            let handle = ev
                .body
                .payload
                .get("handle")
                .and_then(|v| v.as_str())
                .unwrap_or("member")
                .to_string();
            let (invited_by, initial_can) = ev
                .body
                .payload
                .get("ticket")
                .and_then(|t| serde_json::from_value::<InviteTicket>(t.clone()).ok())
                .map(|t| (Some(t.inviter_pubkey), t.can))
                .unwrap_or_else(|| (None, BTreeMap::from([("*".into(), vec!["all".into()])])));
            auth.members.insert(
                pk.clone(),
                MemberRecord {
                    pubkey: pk,
                    handle,
                    invited_by,
                    joined_at_event: ev.id.clone(),
                    initial_can,
                    revoked: false,
                    revoked_at_event: None,
                },
            );
        }
        "member.revoked" => {
            if let Some(target) = ev.body.payload.get("pubkey").and_then(|v| v.as_str()) {
                let pk = auth
                    .canonical_pubkey(&target.to_ascii_lowercase())
                    .to_string();
                if let Some(m) = auth.members.get_mut(&pk) {
                    m.revoked = true;
                    m.revoked_at_event = Some(ev.id.clone());
                } else {
                    auth.members.insert(
                        pk.clone(),
                        MemberRecord {
                            pubkey: pk,
                            handle: "revoked".into(),
                            invited_by: None,
                            joined_at_event: ev.id.clone(),
                            initial_can: BTreeMap::new(),
                            revoked: true,
                            revoked_at_event: Some(ev.id.clone()),
                        },
                    );
                }
            }
        }
        "identity.rotated" => {
            if let Some(proof_val) = ev.body.payload.get("proof")
                && let Ok(proof) = serde_json::from_value::<KeyRotationProof>(proof_val.clone())
            {
                let old_pk = proof.old_pubkey.to_ascii_lowercase();
                let new_pk = proof.new_pubkey.to_ascii_lowercase();
                auth.key_aliases.insert(old_pk.clone(), new_pk.clone());
                if let Some(old_member) = auth.members.get(&old_pk).cloned() {
                    let mut moved = old_member;
                    moved.pubkey = new_pk.clone();
                    auth.members.insert(new_pk, moved);
                }
            }
        }
        "grant.created" => {
            if let Some(id) = ev.body.payload.get("id").and_then(|v| v.as_str()) {
                let principals = ev
                    .body
                    .payload
                    .get("principals")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let can: BTreeMap<String, Value> = ev
                    .body
                    .payload
                    .get("can")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let by = ev
                    .body
                    .payload
                    .get("by")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                auth.grants.insert(
                    id.to_string(),
                    StoredGrantRule {
                        id: id.to_string(),
                        principals,
                        can,
                        by,
                        at: Some(ms_to_iso(ev.body.timestamp)),
                    },
                );
            }
        }
        "grant.updated" => {
            if let Some(id) = ev.body.payload.get("id").and_then(|v| v.as_str())
                && let Some(row) = auth.grants.get_mut(id)
            {
                if let Some(principals) =
                    ev.body.payload.get("principals").and_then(|v| v.as_array())
                {
                    row.principals = principals.clone();
                }
                if let Some(can_val) = ev.body.payload.get("can")
                    && let Ok(can) =
                        serde_json::from_value::<BTreeMap<String, Value>>(can_val.clone())
                {
                    row.can = can;
                }
                row.by = ev
                    .body
                    .payload
                    .get("by")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                row.at = Some(ms_to_iso(ev.body.timestamp));
            }
        }
        "grant.revoked" | "grant.deleted" => {
            if let Some(id) = ev.body.payload.get("id").and_then(|v| v.as_str()) {
                auth.grants.remove(id);
            }
        }
        _ => {}
    }
}

fn ms_to_iso(ms: u64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn author_from_payload(ev: &SignedEvent) -> (String, String, Option<String>) {
    if let Some(by) = ev.body.payload.get("by") {
        let actor = by
            .get("actor")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let principal = by
            .get("principal")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let profile = by
            .get("profile")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        if !actor.is_empty() && !principal.is_empty() {
            return (actor, principal, profile);
        }
    }
    let principal = format!("atlify-board:user:{}", ev.body.principal);
    let profile = ev.body.profile.clone();
    let actor = match &profile {
        Some(p) => format!("{principal}+{p}"),
        None => principal.clone(),
    };
    (actor, principal, profile)
}

pub fn canonical_emoji(emoji: &str) -> String {
    match emoji {
        "+1" => "thumbs_up".into(),
        "-1" => "thumbs_down".into(),
        other => other.to_string(),
    }
}

fn fold_one(mat: &mut MaterializedBoard, ev: &SignedEvent, rank: i64, local_seq: i64) {
    let created_at = ms_to_iso(ev.body.timestamp);
    let et = ev.body.event_type.as_str();
    let p = &ev.body.payload;

    match et {
        "board.created" => {
            apply_board_created_auth(&mut mat.auth, ev);
            return;
        }
        "member.joined" | "member.revoked" | "member.invited" | "key.rotated"
        | "identity.rotated" | "grant.created" | "grant.updated" | "grant.revoked"
        | "grant.deleted" => {
            apply_auth_mutation(&mut mat.auth, ev);
            return;
        }
        "actor.seen" => {
            if let Some(actor_id) = p.get("actor").and_then(|v| v.as_str()) {
                let raw_kind = p.get("kind").and_then(|v| v.as_str()).unwrap_or("person");
                let kind = if raw_kind == "profile" {
                    "agent"
                } else {
                    raw_kind
                }
                .to_string();
                let handle = p
                    .get("handle")
                    .and_then(|v| v.as_str())
                    .unwrap_or(actor_id)
                    .to_string();
                let name = p
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&handle)
                    .to_string();
                let avatar = p.get("avatar").and_then(|v| v.as_str()).map(str::to_string);
                let via = p.get("via").cloned();
                let platform = p
                    .get("platform")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let person = p.get("person").and_then(|v| v.as_str()).map(str::to_string);
                let prev_host = mat.actors.get(actor_id).map(|a| a.host).unwrap_or(false);
                let host = p.get("host").and_then(|v| v.as_bool()).unwrap_or(false) || prev_host;
                let verified = p.get("verified").and_then(|v| v.as_bool()).unwrap_or(false);
                let prev_delegation = mat
                    .actors
                    .get(actor_id)
                    .and_then(|a| a.delegation_can.clone());
                let delegation_can = ev
                    .body
                    .delegation
                    .as_ref()
                    .map(|d| d.can.clone())
                    .or_else(|| {
                        p.get("delegation_can")
                            .and_then(|v| serde_json::from_value(v.clone()).ok())
                    })
                    .or(prev_delegation);
                let actor = FoldedActor {
                    id: actor_id.to_string(),
                    kind,
                    handle,
                    name,
                    avatar,
                    via,
                    platform,
                    person,
                    host,
                    verified,
                    delegation_can,
                };
                meet_above_actors(&mut mat.actors, &actor);
                mat.actors.insert(actor_id.to_string(), actor);
            }
            return;
        }
        "attachment.added" => {
            if let (Some(id), Some(hash)) = (
                p.get("id").and_then(|v| v.as_str()),
                p.get("blake3_hash").and_then(|v| v.as_str()),
            ) {
                mat.attachments.insert(
                    id.to_string(),
                    FoldedAttachment {
                        id: id.to_string(),
                        blake3_hash: hash.to_string(),
                        name: p
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("file")
                            .to_string(),
                        mime_type: p
                            .get("type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("application/octet-stream")
                            .to_string(),
                        size: p.get("size").and_then(|v| v.as_i64()).unwrap_or(0),
                        uploaded_by: p
                            .get("uploadedBy")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        blob_key_hex: p
                            .get("blob_key_hex")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        blob_nonce_hex: p
                            .get("blob_nonce_hex")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                    },
                );
            }
            return;
        }
        "schema.created" => {
            if let (Some(name), Some(version)) = (
                p.get("name").and_then(|v| v.as_str()),
                p.get("version").and_then(|v| v.as_i64()),
            ) {
                let id = format!("{name}@{version}");
                mat.schemas
                    .entry(id.clone())
                    .or_insert_with(|| FoldedSchema {
                        id,
                        name: name.to_string(),
                        version,
                        description: p
                            .get("description")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        schema: p.get("schema").cloned().unwrap_or_else(|| json!({})),
                        by: p
                            .get("by")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        at: created_at.clone(),
                    });
            }
            return;
        }
        "schedule.created" => {
            if let Some(sid) = p.get("id").and_then(|v| v.as_str()) {
                mat.schedules.insert(sid.to_string(), p.clone());
            }
            return;
        }
        "schedule.fired" => {
            if let Some(sid) = p.get("id").and_then(|v| v.as_str())
                && let Some(sched) = mat.schedules.get_mut(sid)
                && let Some(obj) = sched.as_object_mut()
            {
                if let Some(sent) = p.get("sent") {
                    obj.insert("sent".into(), sent.clone());
                }
                if let Some(next) = p.get("next") {
                    obj.insert("next".into(), next.clone());
                }
                if let Some(last) = p.get("last") {
                    obj.insert("last".into(), last.clone());
                }
                if let Some(state) = p.get("state") {
                    obj.insert("state".into(), state.clone());
                }
            }
            return;
        }
        "schedule.canceled" => {
            if let Some(sid) = p.get("id").and_then(|v| v.as_str())
                && let Some(sched) = mat.schedules.get_mut(sid)
                && let Some(obj) = sched.as_object_mut()
            {
                obj.insert("state".into(), json!("canceled"));
                obj.insert("next".into(), Value::Null);
                if let Some(canceled) = p.get("canceled") {
                    obj.insert("canceled".into(), canceled.clone());
                }
            }
            return;
        }
        "batch.recorded" => {
            if let (Some(principal), Some(batch_id), Some(digest), Some(ids)) = (
                p.get("principal").and_then(|v| v.as_str()),
                p.get("batch_id").and_then(|v| v.as_str()),
                p.get("request_digest").and_then(|v| v.as_str()),
                p.get("task_ids").and_then(|v| v.as_array()),
            ) {
                let task_ids: Vec<String> = ids
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                mat.batches
                    .entry((principal.to_string(), batch_id.to_string()))
                    .or_insert_with(|| (digest.to_string(), task_ids));
            }
            return;
        }
        "channel.created" => {
            if let Some(path) = p.get("channel").and_then(|v| v.as_str()) {
                mat.channels
                    .entry(path.to_string())
                    .or_insert_with(|| FoldedChannel {
                        path: path.to_string(),
                        last_seq: local_seq,
                        message_count: 0,
                        thread_count: 0,
                    });
                let (by_actor, _, _) = author_from_payload(ev);
                mat.feed_events.push(FoldedFeedEvent {
                    local_seq,
                    event_id: ev.id.clone(),
                    event_type: et.to_string(),
                    created_at,
                    msg_id: None,
                    channel: Some(path.to_string()),
                    payload: p.clone(),
                    by_actor: Some(by_actor),
                    before_msg: None,
                    after_msg: None,
                });
            }
            return;
        }
        "channel.renamed" => {
            if let (Some(from), Some(to)) = (
                p.get("from").and_then(|v| v.as_str()),
                p.get("to").and_then(|v| v.as_str()),
            ) {
                mat.channel_renames
                    .push((from.to_string(), to.to_string(), rank));
                if let Some(mut ch) = mat.channels.remove(from) {
                    ch.path = to.to_string();
                    mat.channels.insert(to.to_string(), ch);
                } else {
                    mat.channels
                        .entry(to.to_string())
                        .or_insert_with(|| FoldedChannel {
                            path: to.to_string(),
                            last_seq: local_seq,
                            message_count: 0,
                            thread_count: 0,
                        });
                }
                for msg in mat.messages.values_mut() {
                    if msg.channel == from {
                        msg.channel = to.to_string();
                    }
                }
                for st in mat.sync_threads.values_mut() {
                    if st.channel == from {
                        st.channel = to.to_string();
                    }
                }
                for sched in mat.schedules.values_mut() {
                    if sched.get("channel").and_then(|v| v.as_str()) == Some(from)
                        && let Some(obj) = sched.as_object_mut()
                    {
                        obj.insert("channel".into(), json!(to));
                    }
                }
                // Update feed events referencing renamed channel
                let (by_actor, _, _) = author_from_payload(ev);
                mat.feed_events.push(FoldedFeedEvent {
                    local_seq,
                    event_id: ev.id.clone(),
                    event_type: et.to_string(),
                    created_at,
                    msg_id: None,
                    channel: Some(to.to_string()),
                    payload: p.clone(),
                    by_actor: Some(by_actor),
                    before_msg: None,
                    after_msg: None,
                });
            }
            return;
        }
        _ => {}
    }

    // Message / Task / Sync events that appear in the board feed.
    let before_msg: Option<FoldedMessage> = p
        .get("id")
        .and_then(|v| v.as_str())
        .and_then(|id| mat.messages.get(id).cloned());
    let mut feed_msg_id: Option<String> = None;
    let mut feed_channel: Option<String> = None;
    let mut changed = false;

    match et {
        "message.posted" => {
            let msg_id = p
                .get("msg_id")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| message_id_from_event_id(&ev.id));
            let re = p.get("re").and_then(|v| v.as_str()).map(str::to_string);
            let reply_to = p
                .get("replyTo")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            // A reply inherits its root's current channel (handles concurrent channel rename).
            let channel = re
                .as_ref()
                .and_then(|root_id| mat.messages.get(root_id).map(|m| m.channel.clone()))
                .or_else(|| {
                    p.get("channel")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "general".into());
            let thread_key = p
                .get("thread")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    re.as_ref()
                        .and_then(|r| mat.messages.get(r).map(|m| m.thread_key.clone()))
                        .unwrap_or_else(|| ev.id.clone())
                });
            let (by_actor, by_principal, by_profile) = author_from_payload(ev);
            let labels: BTreeMap<String, String> = p
                .get("labels")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let attachments = p
                .get("attachments")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let links = p
                .get("links")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let origin = p.get("origin").cloned().filter(|v| !v.is_null());
            let from_sync = p.get("from").and_then(|v| v.as_str()).map(str::to_string);
            let imported_by = p
                .get("importedBy")
                .and_then(|v| v.as_str())
                .map(str::to_string);

            mat.channels
                .entry(channel.clone())
                .or_insert_with(|| FoldedChannel {
                    path: channel.clone(),
                    last_seq: local_seq,
                    message_count: 0,
                    thread_count: 0,
                });

            let msg = FoldedMessage {
                msg_id: msg_id.clone(),
                event_id: ev.id.clone(),
                channel: channel.clone(),
                text: p
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                re: re.clone(),
                reply_to,
                thread_key: thread_key.clone(),
                labels,
                reactions: BTreeMap::new(),
                by_actor,
                by_principal,
                by_profile,
                no_sync: p.get("noSync").and_then(|v| v.as_bool()).unwrap_or(false),
                origin: origin.clone(),
                from_sync,
                created_at: created_at.clone(),
                edited_at: None,
                deleted: false,
                undelivered: BTreeMap::new(),
                attachments,
                links,
                schedule: p.get("schedule").cloned().filter(|v| !v.is_null()),
                task: None,
                blind: p.get("blind").and_then(|v| v.as_bool()).unwrap_or(false),
                platform_text: false,
                client_id: p
                    .get("clientId")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                imported_by: imported_by.clone(),
                version: 1,
                revision: 1,
                topo_rank: rank,
                local_seq,
                last_activity_rank: rank,
            };

            // Update root's last_activity_rank when a reply arrives.
            if let Some(root_id) = &re {
                if let Some(root) = mat.messages.get_mut(root_id) {
                    root.last_activity_rank = root.last_activity_rank.max(rank);
                }
            } else {
                // Track sync thread entry for root
                mat.sync_threads
                    .entry(thread_key.clone())
                    .or_insert_with(|| FoldedSyncThread {
                        thread_key: thread_key.clone(),
                        root_msg_id: msg_id.clone(),
                        channel: channel.clone(),
                        targets: vec![],
                        external: BTreeMap::new(),
                        kinds: BTreeMap::new(),
                    });
            }

            if let Some(orig) = &origin
                && let (Some(ext_thread), Some(ext_msg)) = (
                    orig.get("thread").and_then(|v| v.as_str()),
                    orig.get("message").and_then(|v| v.as_str()),
                )
            {
                let precise = orig
                    .get("subthread")
                    .and_then(|v| v.as_str())
                    .unwrap_or(ext_thread);
                if re.is_none()
                    && let Some(st) = mat.sync_threads.get_mut(&thread_key)
                {
                    if !st.targets.iter().any(|t| t == ext_thread) {
                        st.targets.push(ext_thread.to_string());
                    }
                    st.kinds.insert(ext_thread.to_string(), "thread".into());
                    st.external
                        .insert(ext_thread.to_string(), ext_thread.to_string());
                }
                mat.sync_copies.insert(
                    (msg_id.clone(), ext_thread.to_string()),
                    FoldedSyncCopy {
                        msg_id: msg_id.clone(),
                        target: ext_thread.to_string(),
                        external_thread: precise.to_string(),
                        external_message: ext_msg.to_string(),
                        files: None,
                        synced_by: imported_by,
                    },
                );
            }

            mat.messages.insert(msg_id.clone(), msg);
            feed_msg_id = Some(msg_id);
            feed_channel = Some(channel);
            changed = true;
        }
        "message.edited" => {
            let signed_principal = format!("atlify-board:user:{}", ev.body.principal);
            if let Some(id) = p.get("id").and_then(|v| v.as_str())
                && let Some(msg) = mat.messages.get_mut(id)
                && !msg.deleted
                && msg.by_principal.eq_ignore_ascii_case(&signed_principal)
            {
                msg.text = p
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&msg.text)
                    .to_string();
                msg.edited_at = Some(created_at.clone());
                let from_sync = p.get("from").and_then(|v| v.as_str());
                msg.platform_text = msg.from_sync.is_none() && from_sync.is_some();
                msg.version += 1;
                msg.revision += 1;
                feed_msg_id = Some(id.to_string());
                feed_channel = Some(msg.channel.clone());
                changed = true;
            }
        }
        "message.deleted" => {
            let signed_principal = format!("atlify-board:user:{}", ev.body.principal);
            if let Some(id) = p.get("id").and_then(|v| v.as_str())
                && let Some(msg) = mat.messages.get_mut(id)
                && !msg.deleted
                && msg.by_principal.eq_ignore_ascii_case(&signed_principal)
            {
                msg.deleted = true;
                msg.text.clear();
                msg.reactions.clear();
                msg.labels.clear();
                msg.attachments.clear();
                msg.links.clear();
                msg.version += 1;
                msg.revision += 1;
                feed_msg_id = Some(id.to_string());
                feed_channel = Some(msg.channel.clone());
                changed = true;
            }
        }
        "reaction.added" => {
            if let (Some(id), Some(raw_emoji)) = (
                p.get("id").and_then(|v| v.as_str()),
                p.get("emoji").and_then(|v| v.as_str()),
            ) && let Some(msg) = mat.messages.get_mut(id)
                && !msg.deleted
            {
                let emoji = canonical_emoji(raw_emoji);
                let (by_actor, _, _) = author_from_payload(ev);
                let actors = msg.reactions.entry(emoji).or_default();
                if !actors.contains(&by_actor) {
                    actors.push(by_actor);
                    msg.version += 1;
                    feed_msg_id = Some(id.to_string());
                    feed_channel = Some(msg.channel.clone());
                    changed = true;
                }
            }
        }
        "reaction.removed" => {
            if let (Some(id), Some(raw_emoji)) = (
                p.get("id").and_then(|v| v.as_str()),
                p.get("emoji").and_then(|v| v.as_str()),
            ) && let Some(msg) = mat.messages.get_mut(id)
                && !msg.deleted
            {
                let emoji = canonical_emoji(raw_emoji);
                let (by_actor, _, _) = author_from_payload(ev);
                if let Some(actors) = msg.reactions.get_mut(&emoji)
                    && let Some(pos) = actors.iter().position(|a| a == &by_actor)
                {
                    actors.remove(pos);
                    if actors.is_empty() {
                        msg.reactions.remove(&emoji);
                    }
                    msg.version += 1;
                    feed_msg_id = Some(id.to_string());
                    feed_channel = Some(msg.channel.clone());
                    changed = true;
                }
            }
        }
        "labels.changed" => {
            if let Some(id) = p.get("id").and_then(|v| v.as_str())
                && let Some(msg) = mat.messages.get_mut(id)
                && !msg.deleted
            {
                if let Some(set) = p.get("set").and_then(|v| v.as_object()) {
                    for (k, v) in set {
                        if let Some(s) = v.as_str() {
                            msg.labels.insert(k.clone(), s.to_string());
                        }
                    }
                }
                if let Some(unset) = p.get("unset").and_then(|v| v.as_array()) {
                    for k in unset {
                        if let Some(s) = k.as_str() {
                            msg.labels.remove(s);
                        }
                    }
                }
                msg.version += 1;
                feed_msg_id = Some(id.to_string());
                feed_channel = Some(msg.channel.clone());
                changed = true;
            }
        }
        "message.linked" => {
            if let Some(id) = p.get("id").and_then(|v| v.as_str())
                && let Some(msg) = mat.messages.get_mut(id)
                && !msg.deleted
            {
                msg.links = p
                    .get("links")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                msg.version += 1;
                feed_msg_id = Some(id.to_string());
                feed_channel = Some(msg.channel.clone());
                changed = true;
            }
        }
        "thread.synced" => {
            if let (Some(thread_key), Some(target)) = (
                p.get("thread").and_then(|v| v.as_str()),
                p.get("target").and_then(|v| v.as_str()),
            ) && let Some(st) = mat.sync_threads.get_mut(thread_key)
            {
                if !st.targets.iter().any(|t| t == target) {
                    st.targets.push(target.to_string());
                }
                if let Some(kind) = p.get("kind").and_then(|v| v.as_str()) {
                    st.kinds.insert(target.to_string(), kind.to_string());
                    if kind == "thread" {
                        st.external.insert(target.to_string(), target.to_string());
                    }
                }
                feed_msg_id = Some(st.root_msg_id.clone());
                feed_channel = Some(st.channel.clone());
                changed = true;
            }
        }
        "message.synced" => {
            if let (Some(id), Some(target), Some(ext)) = (
                p.get("id").and_then(|v| v.as_str()),
                p.get("target").and_then(|v| v.as_str()),
                p.get("external"),
            ) {
                let ext_thread = ext
                    .get("thread")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let ext_msg = ext
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let synced_by = p
                    .get("syncedBy")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                mat.sync_copies.insert(
                    (id.to_string(), target.to_string()),
                    FoldedSyncCopy {
                        msg_id: id.to_string(),
                        target: target.to_string(),
                        external_thread: ext_thread.clone(),
                        external_message: ext_msg,
                        files: None,
                        synced_by,
                    },
                );
                if let Some(msg) = mat.messages.get_mut(id) {
                    if let Some(st) = mat.sync_threads.get_mut(&msg.thread_key)
                        && st.root_msg_id == id
                    {
                        st.external.insert(target.to_string(), ext_thread);
                    }
                    if msg.undelivered.remove(target).is_some() {
                        msg.version += 1;
                    }
                    feed_msg_id = Some(id.to_string());
                    feed_channel = Some(msg.channel.clone());
                    changed = true;
                }
            }
        }
        "message.files_synced" => {
            if let (Some(id), Some(target)) = (
                p.get("id").and_then(|v| v.as_str()),
                p.get("target").and_then(|v| v.as_str()),
            ) {
                let synced_by = p
                    .get("syncedBy")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                if let Some(copy) = mat
                    .sync_copies
                    .get_mut(&(id.to_string(), target.to_string()))
                    && copy.synced_by == synced_by
                {
                    copy.files = p.get("files").cloned();
                }
                if let Some(msg) = mat.messages.get(id) {
                    feed_msg_id = Some(id.to_string());
                    feed_channel = Some(msg.channel.clone());
                    changed = true;
                }
            }
        }
        "message.sync_failed" => {
            if let (Some(id), Some(target), Some(err)) = (
                p.get("id").and_then(|v| v.as_str()),
                p.get("target").and_then(|v| v.as_str()),
                p.get("error").and_then(|v| v.as_str()),
            ) && let Some(msg) = mat.messages.get_mut(id)
            {
                msg.undelivered.insert(target.to_string(), err.to_string());
                msg.version += 1;
                feed_msg_id = Some(id.to_string());
                feed_channel = Some(msg.channel.clone());
                changed = true;
            }
        }
        "task.created" => {
            if let Some(id) = p.get("id").and_then(|v| v.as_str())
                && let Some(msg) = mat.messages.get_mut(id)
                && !msg.deleted
                && msg.re.is_none()
                && msg.task.is_none()
            {
                let (by_actor, by_principal, by_profile) = author_from_payload(ev);
                let by_val = json!({
                    "actor": by_actor,
                    "principal": by_principal,
                    "profile": by_profile,
                });
                let needs: Vec<String> = p
                    .get("needs")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let assigned_for = p.get("for").and_then(|v| v.as_str()).map(str::to_string);
                let state = if needs.is_empty() {
                    "ready".to_string()
                } else {
                    "waiting".to_string()
                };
                let needs_by = if needs.is_empty() {
                    None
                } else {
                    Some(by_val.clone())
                };
                msg.task = Some(FoldedTask {
                    state: state.clone(),
                    owner: by_principal,
                    by: by_actor,
                    assigned_for,
                    assigned_by: Some(by_val),
                    needs,
                    needs_by,
                    epoch: 0,
                    claim: None,
                    blocked: None,
                    result: None,
                    reason: None,
                });
                msg.labels.insert("board.task".into(), state);
                msg.version += 1;
                feed_msg_id = Some(id.to_string());
                feed_channel = Some(msg.channel.clone());
                changed = true;
            }
        }
        t if t.starts_with("task.") => {
            if let Some(id) = p.get("id").and_then(|v| v.as_str())
                && let Some(msg) = mat.messages.get_mut(id)
                && let Some(task) = msg.task.as_mut()
                && fold_task_mutation(task, ev)
            {
                if !msg.deleted {
                    msg.labels.insert("board.task".into(), task.state.clone());
                }
                msg.version += 1;
                feed_msg_id = Some(id.to_string());
                feed_channel = Some(msg.channel.clone());
                changed = true;
            }
        }
        _ => {}
    }

    if changed {
        let by_actor = ev
            .body
            .payload
            .get("by")
            .and_then(|b| b.get("actor"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        // Strip claim secret token hash from feed payload just like upstream `@vercel/board`!
        let mut clean_payload = p.clone();
        if let Some(obj) = clean_payload.as_object_mut() {
            obj.remove("token");
        }
        let after_msg = feed_msg_id
            .as_ref()
            .and_then(|id| mat.messages.get(id).cloned());
        mat.feed_events.push(FoldedFeedEvent {
            local_seq,
            event_id: ev.id.clone(),
            event_type: et.to_string(),
            created_at,
            msg_id: feed_msg_id,
            channel: feed_channel,
            payload: clean_payload,
            by_actor,
            before_msg,
            after_msg,
        });
    }
}

fn fold_task_mutation(task: &mut FoldedTask, ev: &SignedEvent) -> bool {
    let p = &ev.body.payload;
    let (by_actor, by_principal, by_profile) = author_from_payload(ev);
    let by_val = json!({
        "actor": by_actor,
        "principal": by_principal,
        "profile": by_profile,
    });
    match ev.body.event_type.as_str() {
        "task.assigned" => {
            let next_for = p.get("for").and_then(|v| v.as_str()).map(str::to_string);
            if task.assigned_for == next_for {
                return false;
            }
            task.assigned_for = next_for;
            task.assigned_by = Some(by_val);
            true
        }
        "task.needs_changed" => {
            if !matches!(task.state.as_str(), "waiting" | "ready" | "blocked") {
                return false;
            }
            let needs: Vec<String> = p
                .get("needs")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            task.needs_by = if needs.is_empty() { None } else { Some(by_val) };
            task.needs = needs;
            if task.state != "blocked" {
                task.state = if task.needs.is_empty() {
                    "ready".into()
                } else {
                    "waiting".into()
                };
            }
            true
        }
        "task.ready" => {
            if task.state != "waiting" {
                return false;
            }
            task.state = "ready".into();
            true
        }
        "task.claimed" => {
            let epoch = p.get("epoch").and_then(|v| v.as_i64()).unwrap_or(0);
            if task.state != "ready" || epoch != task.epoch + 1 {
                // Deterministic conflict resolution for concurrent offline claims at the same epoch:
                // the first claim in canonical Kahn-heap order wins; subsequent concurrent claims are no-ops.
                return false;
            }
            let until = p
                .get("until")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let token_hash = p
                .get("token")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            task.state = "claimed".into();
            task.epoch = epoch;
            task.claim = Some(FoldedTaskClaim {
                actor: by_actor,
                until,
                token_hash,
            });
            true
        }
        "task.renewed" => {
            let epoch = p.get("epoch").and_then(|v| v.as_i64()).unwrap_or(0);
            if task.state != "claimed" || task.epoch != epoch {
                return false;
            }
            if let (Some(claim), Some(until)) =
                (task.claim.as_mut(), p.get("until").and_then(|v| v.as_str()))
            {
                claim.until = until.to_string();
                true
            } else {
                false
            }
        }
        "task.released" | "task.expired" => {
            let epoch = p.get("epoch").and_then(|v| v.as_i64()).unwrap_or(0);
            if task.state != "claimed" || task.epoch != epoch {
                return false;
            }
            task.state = "ready".into();
            task.claim = None;
            true
        }
        "task.completed" => {
            let epoch = p.get("epoch").and_then(|v| v.as_i64()).unwrap_or(0);
            if task.state != "claimed" || task.epoch != epoch {
                return false;
            }
            task.state = "completed".into();
            task.claim = None;
            task.result = p.get("result").and_then(|v| v.as_str()).map(str::to_string);
            true
        }
        "task.failed" => {
            let epoch = p.get("epoch").and_then(|v| v.as_i64()).unwrap_or(0);
            if task.state != "claimed" || task.epoch != epoch {
                return false;
            }
            task.state = "failed".into();
            task.claim = None;
            task.reason = p.get("reason").and_then(|v| v.as_str()).map(str::to_string);
            true
        }
        "task.blocked" => {
            if !matches!(task.state.as_str(), "waiting" | "ready" | "claimed") {
                return false;
            }
            task.state = "blocked".into();
            task.claim = None;
            task.blocked = Some(FoldedTaskBlocked {
                kind: p.get("kind").and_then(|v| v.as_str()).map(str::to_string),
                reason: p
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            });
            true
        }
        "task.unblocked" => {
            if task.state != "blocked" {
                return false;
            }
            task.state = if task.needs.is_empty() {
                "ready".into()
            } else {
                "waiting".into()
            };
            task.blocked = None;
            true
        }
        "task.canceled" => {
            if matches!(task.state.as_str(), "completed" | "canceled") {
                return false;
            }
            task.state = "canceled".into();
            task.claim = None;
            task.blocked = None;
            task.reason = p.get("reason").and_then(|v| v.as_str()).map(str::to_string);
            true
        }
        "task.reopened" => {
            if !matches!(task.state.as_str(), "completed" | "failed" | "canceled") {
                return false;
            }
            task.state = "ready".into();
            task.claim = None;
            task.blocked = None;
            task.result = None;
            task.reason = None;
            true
        }
        _ => false,
    }
}

/// Mirror upstream `meetAbove`: when `principal+claude/812` writes, ensure `principal+claude` exists.
fn meet_above_actors(actors: &mut BTreeMap<String, FoldedActor>, under: &FoldedActor) {
    if under.kind != "agent" {
        return;
    }
    let Some(plus_idx) = under.id.find('+') else {
        return;
    };
    let principal = &under.id[..plus_idx];
    let profile = &under.id[plus_idx + 1..];
    if !profile.contains('/') {
        return;
    }
    let lower_handle = under.handle.to_ascii_lowercase();
    if !lower_handle.ends_with(&format!("/{profile}")) {
        return;
    }
    let mut cur_profile = profile.to_string();
    let mut cur_handle = under.handle.clone();
    while let Some(slash) = cur_profile.rfind('/') {
        cur_profile.truncate(slash);
        if let Some(h_slash) = cur_handle.rfind('/') {
            cur_handle.truncate(h_slash);
        }
        let parent_id = format!("{principal}+{cur_profile}");
        actors
            .entry(parent_id.clone())
            .or_insert_with(|| FoldedActor {
                id: parent_id,
                kind: "agent".into(),
                handle: cur_handle.clone(),
                name: under.name.clone(),
                avatar: None,
                via: under.via.clone(),
                platform: None,
                person: None,
                host: under.host,
                verified: false,
                delegation_can: None,
            });
    }
}
