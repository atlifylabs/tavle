use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use atlify_board_identity::{InviteTicket, keys::KeyRotationProof};

use crate::event::{EventError, SignedEvent};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Permission {
    Read,
    Post,
    React,
    Label,
    Sync,
    Manage,
}

impl Permission {
    pub fn all() -> BTreeSet<Permission> {
        [
            Permission::Read,
            Permission::Post,
            Permission::React,
            Permission::Label,
            Permission::Sync,
            Permission::Manage,
        ]
        .into_iter()
        .collect()
    }

    pub fn from_str_name(s: &str) -> Option<Self> {
        match s {
            "read" => Some(Self::Read),
            "post" => Some(Self::Post),
            "react" => Some(Self::React),
            "label" => Some(Self::Label),
            "sync" => Some(Self::Sync),
            "manage" => Some(Self::Manage),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Post => "post",
            Self::React => "react",
            Self::Label => "label",
            Self::Sync => "sync",
            Self::Manage => "manage",
        }
    }
}

/// Expand permissions with upstream `@vercel/board` implication rules:
/// `react`, `label`, `sync` imply `read`; `manage` implies all.
pub fn expand_permissions(raw: &[String]) -> BTreeSet<Permission> {
    let mut out = BTreeSet::new();
    for name in raw {
        if name == "all" {
            return Permission::all();
        }
        if let Some(p) = Permission::from_str_name(name) {
            add_with_implications(&mut out, p);
        }
    }
    out
}

fn add_with_implications(set: &mut BTreeSet<Permission>, p: Permission) {
    if !set.insert(p) {
        return;
    }
    match p {
        Permission::React | Permission::Label | Permission::Sync => {
            add_with_implications(set, Permission::Read);
        }
        Permission::Manage => {
            for all in Permission::all() {
                set.insert(all);
            }
        }
        Permission::Read | Permission::Post => {}
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelPattern {
    All,
    Exact(String),
    Subtree(String),
}

impl ChannelPattern {
    pub fn parse(pattern: &str) -> Option<Self> {
        if pattern == "*" {
            return Some(Self::All);
        }
        if let Some(prefix) = pattern.strip_suffix('/') {
            if !prefix.is_empty() {
                return Some(Self::Subtree(prefix.to_string()));
            }
            return None;
        }
        if !pattern.is_empty() {
            Some(Self::Exact(pattern.to_string()))
        } else {
            None
        }
    }

    pub fn matches(&self, channel: &str) -> bool {
        match self {
            Self::All => true,
            Self::Exact(path) => channel == path,
            Self::Subtree(prefix) => {
                channel == prefix || channel.starts_with(&format!("{prefix}/"))
            }
        }
    }

    /// Higher specificity beats lower specificity (Exact > longer Subtree > shorter Subtree > All).
    pub fn specificity(&self) -> (u8, usize) {
        match self {
            Self::All => (0, 0),
            Self::Subtree(p) => (1, p.len()),
            Self::Exact(p) => (2, p.len()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredGrantRule {
    pub id: String,
    pub principals: Vec<serde_json::Value>,
    pub can: BTreeMap<String, serde_json::Value>,
    pub by: Option<String>,
    pub at: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RevocationPolicy {
    /// Fail-closed: concurrent offline writes by a revoked member not causally preceding revocation are excluded.
    #[default]
    StrictDrop,
    /// Permissive: only writes causally after the revocation event are rejected.
    CausalOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemberRecord {
    pub pubkey: String,
    pub handle: String,
    pub invited_by: Option<String>,
    pub joined_at_event: String,
    pub initial_can: BTreeMap<String, Vec<String>>,
    pub revoked: bool,
    pub revoked_at_event: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct BoardAuthState {
    pub board_id: String,
    pub creator_pubkey: String,
    pub private: bool,
    pub revocation_policy: RevocationPolicy,
    pub members: BTreeMap<String, MemberRecord>,
    /// Key rotation aliases: old_pubkey -> new_pubkey (for resolving rotated principals).
    pub key_aliases: BTreeMap<String, String>,
    /// Active board grants (g1, g2, g3, and user grants).
    pub grants: BTreeMap<String, StoredGrantRule>,
}

impl BoardAuthState {
    pub fn canonical_pubkey<'a>(&'a self, pubkey: &'a str) -> &'a str {
        let mut cur = pubkey;
        for _ in 0..16 {
            if let Some(next) = self.key_aliases.get(cur) {
                cur = next.as_str();
            } else {
                break;
            }
        }
        cur
    }

    pub fn is_active_member(&self, pubkey: &str) -> bool {
        let pk = self.canonical_pubkey(pubkey);
        if pk.eq_ignore_ascii_case(&self.creator_pubkey) {
            return self.members.get(pk).map(|m| !m.revoked).unwrap_or(true);
        }
        self.members.get(pk).map(|m| !m.revoked).unwrap_or(false)
    }
}

#[derive(Debug, Clone)]
pub struct EffectiveAccess {
    pub rules: Vec<(ChannelPattern, BTreeSet<Permission>)>,
}

impl EffectiveAccess {
    pub fn can(&self, perm: Permission, channel: &str) -> bool {
        let mut best_spec: Option<(u8, usize)> = None;
        let mut merged = BTreeSet::new();
        for (pat, perms) in &self.rules {
            if pat.matches(channel) {
                let spec = pat.specificity();
                match best_spec {
                    None => {
                        best_spec = Some(spec);
                        merged = perms.clone();
                    }
                    Some(cur) if spec > cur => {
                        best_spec = Some(spec);
                        merged = perms.clone();
                    }
                    Some(cur) if spec == cur => {
                        merged.extend(perms.iter().copied());
                    }
                    _ => {}
                }
            }
        }
        merged.contains(&perm)
    }

    pub fn can_at_star(&self, perm: Permission) -> bool {
        self.can(perm, "*")
    }
}

pub fn evaluate_access(
    auth: &BoardAuthState,
    principal_pubkey: &str,
    delegation_can: Option<&BTreeMap<String, Vec<String>>>,
) -> EffectiveAccess {
    let pk = auth.canonical_pubkey(principal_pubkey);
    if !auth.is_active_member(pk) {
        return EffectiveAccess { rules: vec![] };
    }
    let mut base_rules: Vec<(ChannelPattern, BTreeSet<Permission>)> = Vec::new();

    // Board creator has full access unless explicitly narrowed by grants.
    if pk.eq_ignore_ascii_case(&auth.creator_pubkey) {
        base_rules.push((ChannelPattern::All, Permission::all()));
    } else if let Some(member) = auth.members.get(pk) {
        for (pat_str, perms) in &member.initial_can {
            if let Some(pat) = ChannelPattern::parse(pat_str) {
                base_rules.push((pat, expand_permissions(perms)));
            }
        }
    }

    // Apply board-level grants matching this user, all-users, or everyone (respecting specificity).
    let mut grant_rules = evaluate_grants_for_user(auth, pk);
    if !grant_rules.is_empty() {
        // Combine initial member cap with grants (grants can narrow or grant specific channels).
        base_rules.append(&mut grant_rules);
    }

    let base = EffectiveAccess { rules: base_rules };

    // Intersect with delegation scope if present (delegation can NEVER widen permissions).
    if let Some(del_can) = delegation_can {
        let del_rules: Vec<(ChannelPattern, BTreeSet<Permission>)> = del_can
            .iter()
            .filter_map(|(k, v)| Some((ChannelPattern::parse(k)?, expand_permissions(v))))
            .collect();
        let del_access = EffectiveAccess { rules: del_rules };
        let mut combined = Vec::new();
        let mut patterns: BTreeSet<String> = BTreeSet::new();
        patterns.insert("*".into());
        for (p, _) in &base.rules {
            patterns.insert(pattern_to_string(p));
        }
        for k in del_can.keys() {
            patterns.insert(k.clone());
        }
        for pat_str in patterns {
            if let Some(pat) = ChannelPattern::parse(&pat_str) {
                let sample = match &pat {
                    ChannelPattern::All => "__sample__",
                    ChannelPattern::Exact(c) => c.as_str(),
                    ChannelPattern::Subtree(p) => p.as_str(),
                };
                let mut perms = BTreeSet::new();
                for perm in Permission::all() {
                    if base.can(perm, sample) && del_access.can(perm, sample) {
                        perms.insert(perm);
                    }
                }
                combined.push((pat, perms));
            }
        }
        EffectiveAccess { rules: combined }
    } else {
        base
    }
}

fn pattern_to_string(p: &ChannelPattern) -> String {
    match p {
        ChannelPattern::All => "*".into(),
        ChannelPattern::Exact(s) => s.clone(),
        ChannelPattern::Subtree(s) => format!("{s}/"),
    }
}

fn evaluate_grants_for_user(
    auth: &BoardAuthState,
    user_pubkey: &str,
) -> Vec<(ChannelPattern, BTreeSet<Permission>)> {
    // Track per-pattern highest principal level: 3=user, 2=all-users, 1=everyone.
    let mut by_pattern: BTreeMap<String, (u8, BTreeSet<Permission>)> = BTreeMap::new();
    for grant in auth.grants.values() {
        let mut best_level = 0u8;
        for p in &grant.principals {
            let kind = p.get("kind").and_then(|v| v.as_str()).unwrap_or("");
            let level = match kind {
                "user" => {
                    let uid = p.get("userId").and_then(|v| v.as_str()).unwrap_or("");
                    if uid.eq_ignore_ascii_case(user_pubkey) {
                        3
                    } else {
                        0
                    }
                }
                "all-users" => 2,
                "everyone" => 1,
                _ => 0,
            };
            best_level = best_level.max(level);
        }
        if best_level == 0 {
            continue;
        }
        for (pat_str, val) in &grant.can {
            let perms = parse_can_value(val);
            match by_pattern.get_mut(pat_str) {
                None => {
                    by_pattern.insert(pat_str.clone(), (best_level, perms));
                }
                Some((lvl, existing)) => {
                    if best_level > *lvl {
                        *lvl = best_level;
                        *existing = perms;
                    } else if best_level == *lvl {
                        existing.extend(perms);
                    }
                }
            }
        }
    }
    by_pattern
        .into_iter()
        .filter_map(|(k, (_, perms))| Some((ChannelPattern::parse(&k)?, perms)))
        .collect()
}

pub fn parse_can_value(val: &serde_json::Value) -> BTreeSet<Permission> {
    if let Some(s) = val.as_str() {
        if s == "all" {
            return Permission::all();
        }
        if s == "none" {
            return BTreeSet::new();
        }
        return expand_permissions(&[s.to_string()]);
    }
    if let Some(arr) = val.as_array() {
        let names: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        return expand_permissions(&names);
    }
    BTreeSet::new()
}

/// Independently verify whether `event` is authorized under `auth` state (derived from causal ancestors).
pub fn check_event_authorization(
    auth: &BoardAuthState,
    event: &SignedEvent,
    target_channel: Option<&str>,
) -> Result<(), EventError> {
    let et = event.body.event_type.as_str();

    // Genesis board creation: always authorized by its creator.
    if et == "board.created" {
        if !event.body.parents.is_empty() {
            return Err(EventError::Unauthorized(
                "board.created must have no parents".into(),
            ));
        }
        return Ok(());
    }

    // Joining a board requires a valid signed invitation from an active manager.
    if et == "member.joined" {
        if auth.is_active_member(&event.body.principal) {
            return Ok(());
        }
        let ticket_val = event.body.payload.get("ticket").ok_or_else(|| {
            EventError::Unauthorized("member.joined missing signed ticket".into())
        })?;
        let ticket: InviteTicket = serde_json::from_value(ticket_val.clone())
            .map_err(|e| EventError::Unauthorized(format!("invalid invite ticket: {e}")))?;
        if ticket.board_id != event.body.board {
            return Err(EventError::Unauthorized(
                "invite ticket board_id mismatch".into(),
            ));
        }
        ticket.verify(event.body.timestamp, Some(&event.body.principal))?;
        let inviter_access = evaluate_access(auth, &ticket.inviter_pubkey, None);
        if !inviter_access.can(Permission::Manage, "*") {
            return Err(EventError::Unauthorized(
                "inviter does not have manage permission on this board".into(),
            ));
        }
        return Ok(());
    }

    // Identity key rotation requires dual-signed proof.
    if et == "identity.rotated" {
        let proof_val = event
            .body
            .payload
            .get("proof")
            .ok_or_else(|| EventError::Unauthorized("identity.rotated missing proof".into()))?;
        let proof: KeyRotationProof = serde_json::from_value(proof_val.clone())
            .map_err(|e| EventError::Unauthorized(format!("invalid rotation proof: {e}")))?;
        proof.verify()?;
        if !auth.is_active_member(&proof.old_pubkey) {
            return Err(EventError::Unauthorized(
                "cannot rotate non-member or revoked identity".into(),
            ));
        }
        return Ok(());
    }

    // All other events require an active board member principal.
    if !auth.is_active_member(&event.body.principal) {
        return Err(EventError::Unauthorized(format!(
            "principal {} is not an active member of board {}",
            event.body.principal, event.body.board
        )));
    }

    let del_can = event.body.delegation.as_ref().map(|d| &d.can);
    let access = evaluate_access(auth, &event.body.principal, del_can);

    // Presence/actor metadata is allowed if the principal/delegation has Read on at least one channel.
    if et == "actor.seen" {
        let has_any_read = access
            .rules
            .iter()
            .any(|(_, perms)| perms.contains(&Permission::Read));
        if !has_any_read {
            return Err(EventError::Unauthorized(format!(
                "principal {} lacks Read permission on any channel",
                event.body.principal
            )));
        }
        return Ok(());
    }

    let ch = target_channel
        .or_else(|| event.body.payload.get("channel").and_then(|v| v.as_str()))
        .unwrap_or("*");

    let required = match et {
        "member.invited" | "member.revoked" | "key.rotated" => Permission::Manage,
        "grant.created" | "grant.updated" | "grant.revoked" => Permission::Manage,
        "schema.created" => Permission::Manage,
        "channel.renamed" => Permission::Manage,
        "channel.created" => Permission::Post,
        "message.posted" | "message.edited" | "message.deleted" | "message.linked" => {
            Permission::Post
        }
        "reaction.added" | "reaction.removed" => Permission::React,
        "labels.changed" => Permission::Label,
        "attachment.added" => Permission::Post,
        "schedule.created" | "schedule.fired" | "schedule.canceled" => Permission::Post,
        t if t.starts_with("task.") => Permission::Label,
        "thread.synced" | "message.synced" | "message.files_synced" | "message.sync_failed" => {
            Permission::Sync
        }
        _ => Permission::Post,
    };

    if !access.can(required, ch) {
        return Err(EventError::Unauthorized(format!(
            "principal {} lacks {:?} permission on channel '{}'",
            event.body.principal, required, ch
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::WireEnvelope;
    use crate::hlc::HlcClock;
    use atlify_board_identity::{BoardKeyEpoch, DelegationGrant, DelegationKind, IdentityKeypair};

    #[test]
    fn canonical_event_sign_verify_and_tamper_rejection() {
        let alice = IdentityKeypair::generate();
        let clock = HlcClock::new(alice.public_key_hex());
        let hlc = clock.tick_at(1_700_000_000_000);
        let ev = SignedEvent::create_and_sign(
            &alice,
            alice.public_key_hex(),
            None,
            None,
            "brd_1".into(),
            vec![],
            1,
            hlc,
            1_700_000_000_000,
            "board.created",
            serde_json::json!({ "name": "engineering", "private": true }),
        )
        .unwrap();
        ev.verify_cryptography().unwrap();
        assert!(ev.message_id().starts_with("msg_"));
        assert_eq!(ev.message_id().len(), 36);

        // Tamper payload -> fails ID and signature check.
        let mut tampered = ev.clone();
        tampered.body.payload = serde_json::json!({ "name": "hacked" });
        assert!(tampered.verify_cryptography().is_err());

        // Private envelope round-trip.
        let key = BoardKeyEpoch::generate(1);
        let env = WireEnvelope::seal(&ev, Some(&key)).unwrap();
        let opened = env.open(|e| (e == 1).then_some(key.secret)).unwrap();
        assert_eq!(opened, ev);
        assert!(env.open(|_| Some([99u8; 32])).is_err());
    }

    #[test]
    fn delegation_scoping_and_authz_enforcement() {
        let alice = IdentityKeypair::generate();
        let bob = IdentityKeypair::generate();
        let claude = IdentityKeypair::generate();

        let mut auth = BoardAuthState {
            board_id: "brd_1".into(),
            creator_pubkey: alice.public_key_hex(),
            private: true,
            revocation_policy: RevocationPolicy::StrictDrop,
            members: BTreeMap::new(),
            key_aliases: BTreeMap::new(),
            grants: BTreeMap::new(),
        };
        auth.members.insert(
            alice.public_key_hex(),
            MemberRecord {
                pubkey: alice.public_key_hex(),
                handle: "alice".into(),
                invited_by: None,
                joined_at_event: "ev_genesis".into(),
                initial_can: BTreeMap::from([("*".into(), vec!["all".into()])]),
                revoked: false,
                revoked_at_event: None,
            },
        );

        let clock = HlcClock::new(claude.public_key_hex());
        // Agent delegated only for "engineering/" read+post
        let del = DelegationGrant::issue(
            &alice,
            "alice".into(),
            claude.public_key_hex(),
            DelegationKind::Agent,
            Some("claude".into()),
            Some("brd_1".into()),
            BTreeMap::from([("engineering/".into(), vec!["read".into(), "post".into()])]),
            1_000,
            Some(9_000),
        )
        .unwrap();

        let ok_ev = SignedEvent::create_and_sign(
            &claude,
            alice.public_key_hex(),
            Some("claude".into()),
            Some(del.clone()),
            "brd_1".into(),
            vec!["ev_genesis".into()],
            1,
            clock.tick_at(2_000),
            2_000,
            "message.posted",
            serde_json::json!({ "channel": "engineering/backend", "text": "hello" }),
        )
        .unwrap();
        ok_ev.verify_cryptography().unwrap();
        check_event_authorization(&auth, &ok_ev, Some("engineering/backend")).unwrap();

        // Out-of-scope channel rejected!
        let bad_channel_ev = SignedEvent::create_and_sign(
            &claude,
            alice.public_key_hex(),
            Some("claude".into()),
            Some(del),
            "brd_1".into(),
            vec!["ev_genesis".into()],
            2,
            clock.tick_at(2_001),
            2_001,
            "message.posted",
            serde_json::json!({ "channel": "hr/salaries", "text": "sneaky" }),
        )
        .unwrap();
        assert!(check_event_authorization(&auth, &bad_channel_ev, Some("hr/salaries")).is_err());

        // Non-member Bob rejected!
        let unauth_ev = SignedEvent::create_and_sign(
            &bob,
            bob.public_key_hex(),
            None,
            None,
            "brd_1".into(),
            vec!["ev_genesis".into()],
            1,
            clock.tick_at(2_002),
            2_002,
            "message.posted",
            serde_json::json!({ "channel": "engineering", "text": "intruder" }),
        )
        .unwrap();
        assert!(check_event_authorization(&auth, &unauth_ev, Some("engineering")).is_err());
    }
}
