use std::collections::BTreeMap;

use atlify_board_core::{BoardSnapshot, ThreadDetail, ThreadSummary, display_actor};
use atlify_board_storage::fold::{FoldedActor, FoldedMessage};
use serde_json::{Map, Value, json};

pub(crate) fn truncate_preview(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

/// Produce a context-window-friendly JSON representation of a message, omitting
/// bulky or empty fields while keeping all actionable IDs, task state, and metadata.
pub(crate) fn compact_message(m: &FoldedMessage, actors: &[FoldedActor]) -> Value {
    let mut obj = Map::new();
    obj.insert("msg_id".into(), json!(m.msg_id));
    obj.insert("channel".into(), json!(m.channel));
    obj.insert("by".into(), json!(display_actor(&m.by_actor, actors)));
    obj.insert("text".into(), json!(m.text));
    obj.insert("created_at".into(), json!(m.created_at));
    obj.insert("local_seq".into(), json!(m.local_seq));

    if let Some(re) = &m.re {
        obj.insert("re".into(), json!(re));
    }
    if let Some(edited) = &m.edited_at {
        obj.insert("edited_at".into(), json!(edited));
    }
    if !m.labels.is_empty() {
        obj.insert("labels".into(), json!(m.labels));
    }
    if !m.reactions.is_empty() {
        let counts: BTreeMap<&String, usize> = m
            .reactions
            .iter()
            .filter(|(_, users)| !users.is_empty())
            .map(|(emoji, users)| (emoji, users.len()))
            .collect();
        if !counts.is_empty() {
            obj.insert("reactions".into(), json!(counts));
        }
    }
    if !m.attachments.is_empty() {
        let atts: Vec<Value> = m
            .attachments
            .iter()
            .map(|a| {
                let mut entry = Map::new();
                if let Some(id) = a.get("id").and_then(|v| v.as_str()) {
                    entry.insert("id".into(), json!(id));
                }
                if let Some(name) = a.get("name").and_then(|v| v.as_str()) {
                    entry.insert("name".into(), json!(name));
                }
                if let Some(size) = a.get("size").and_then(|v| v.as_i64()) {
                    entry.insert("bytes".into(), json!(size));
                }
                if let Some(mime) = a.get("mime_type").and_then(|v| v.as_str()) {
                    entry.insert("mime".into(), json!(mime));
                }
                Value::Object(entry)
            })
            .collect();
        obj.insert("attachments".into(), Value::Array(atts));
    }
    if let Some(t) = &m.task {
        let mut tobj = Map::new();
        tobj.insert("state".into(), json!(t.state));
        if let Some(assignee) = &t.assigned_for {
            tobj.insert("for".into(), json!(assignee));
        }
        if !t.needs.is_empty() {
            tobj.insert("needs".into(), json!(t.needs));
        }
        if let Some(claim) = &t.claim {
            tobj.insert(
                "claimed_by".into(),
                json!(display_actor(&claim.actor, actors)),
            );
            tobj.insert("claim_until".into(), json!(claim.until));
        }
        if let Some(blocked) = &t.blocked {
            tobj.insert("blocked_reason".into(), json!(blocked.reason));
        }
        if let Some(result) = &t.result {
            tobj.insert("result".into(), json!(result));
        }
        if let Some(reason) = &t.reason {
            tobj.insert("reason".into(), json!(reason));
        }
        obj.insert("task".into(), Value::Object(tobj));
    }

    Value::Object(obj)
}

pub(crate) fn compact_thread_detail(detail: &ThreadDetail, actors: &[FoldedActor]) -> Value {
    json!({
        "message": compact_message(&detail.message, actors),
        "replies": detail
            .replies
            .iter()
            .map(|r| compact_message(r, actors))
            .collect::<Vec<_>>(),
    })
}

pub(crate) fn compact_thread_summary(summary: &ThreadSummary, actors: &[FoldedActor]) -> Value {
    let mut obj = Map::new();
    obj.insert("message".into(), compact_message(&summary.message, actors));
    obj.insert("replies".into(), json!(summary.replies));
    if let Some(latest) = &summary.latest_reply {
        obj.insert("latest_reply".into(), compact_message(latest, actors));
    }
    Value::Object(obj)
}

pub(crate) fn collect_agent_summaries(snap: &BoardSnapshot) -> Vec<Value> {
    let revoked_pks = atlify_board_core::revoked_member_pubkeys(&snap.members);
    snap.actors
        .iter()
        .filter(|a| {
            a.kind == "agent"
                && a.via.is_some()
                && !atlify_board_core::is_actor_revoked(a, &revoked_pks)
                && !a
                    .id
                    .split_once('+')
                    .is_some_and(|(_, p)| !p.eq_ignore_ascii_case(&a.name))
        })
        .map(|a| {
            let via = a
                .via
                .as_ref()
                .and_then(|v| v.get("handle").or_else(|| v.get("name")))
                .and_then(|v| v.as_str())
                .unwrap_or("peer");
            let is_mine = a
                .via
                .as_ref()
                .and_then(|v| v.get("id").and_then(|x| x.as_str()))
                .is_some_and(|id| id == snap.me.principal);
            let pol = if is_mine {
                snap.agent_policies
                    .iter()
                    .find(|p| p.profile.eq_ignore_ascii_case(&a.name))
            } else {
                None
            };
            let (role, summary, can) = if let Some(p) = pol {
                (
                    p.role.clone(),
                    atlify_board_core::describe_agent_capabilities(&p.can, p.paused),
                    Some(p.can.clone()),
                )
            } else if let Some(dc) = &a.delegation_can {
                let paused = dc.is_empty();
                (
                    atlify_board_core::classify_role_from_can(dc, paused),
                    atlify_board_core::describe_agent_capabilities(dc, paused),
                    Some(dc.clone()),
                )
            } else {
                (
                    "unrestricted".into(),
                    format!("inherits @{via}'s full board permissions (no pinned policy)"),
                    None,
                )
            };
            json!({
                "profile": a.name,
                "via": via,
                "local": is_mine,
                "role": role,
                "summary": summary,
                "can": can,
            })
        })
        .collect()
}

pub(crate) fn build_digest(
    snap: &BoardSnapshot,
    recent: usize,
    channel_filter: Option<&str>,
) -> Value {
    let ch_want = channel_filter.map(|c| c.trim().trim_start_matches('#'));

    let channels: Vec<Value> = snap
        .channels
        .iter()
        .filter(|c| ch_want.is_none_or(|w| c.path.eq_ignore_ascii_case(w)))
        .map(|c| {
            json!({
                "path": c.path,
                "threads": c.thread_count,
                "messages": c.message_count,
                "last_seq": c.last_seq,
            })
        })
        .collect();

    let agents: Vec<Value> = collect_agent_summaries(snap)
        .into_iter()
        .map(|a| {
            json!({
                "profile": a["profile"],
                "via": a["via"],
                "local": a["local"],
                "role": a["role"],
            })
        })
        .collect();

    let mut replies_by_root: BTreeMap<&str, Vec<&FoldedMessage>> = BTreeMap::new();
    let mut roots: Vec<&FoldedMessage> = Vec::new();
    let mut task_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut active_tasks: Vec<Value> = Vec::new();

    for m in &snap.messages {
        if m.deleted {
            continue;
        }
        if ch_want.is_some_and(|w| !m.channel.eq_ignore_ascii_case(w)) {
            continue;
        }
        if let Some(re) = &m.re {
            replies_by_root.entry(re.as_str()).or_default().push(m);
        } else if m.task.is_none() {
            roots.push(m);
        }
        if let Some(t) = &m.task {
            *task_counts.entry(t.state.clone()).or_insert(0) += 1;
            if !matches!(t.state.as_str(), "completed" | "canceled") {
                active_tasks.push(compact_message(m, &snap.actors));
            }
        }
    }

    roots.sort_by(|a, b| {
        b.last_activity_rank
            .cmp(&a.last_activity_rank)
            .then_with(|| b.local_seq.cmp(&a.local_seq))
    });
    roots.truncate(recent);

    let recent_threads: Vec<Value> = roots
        .into_iter()
        .map(|root| {
            let replies = replies_by_root
                .get(root.msg_id.as_str())
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            let latest = replies.iter().max_by_key(|r| r.topo_rank).copied();
            let mut obj = Map::new();
            obj.insert("msg_id".into(), json!(root.msg_id));
            obj.insert("channel".into(), json!(root.channel));
            obj.insert(
                "by".into(),
                json!(display_actor(&root.by_actor, &snap.actors)),
            );
            obj.insert("text".into(), json!(truncate_preview(&root.text, 280)));
            obj.insert("replies".into(), json!(replies.len()));
            obj.insert("created_at".into(), json!(root.created_at));
            obj.insert("local_seq".into(), json!(root.local_seq));
            if let Some(t) = &root.task {
                obj.insert("task_state".into(), json!(t.state));
                if let Some(assignee) = &t.assigned_for {
                    obj.insert("task_for".into(), json!(assignee));
                }
            }
            if let Some(lr) = latest {
                obj.insert(
                    "latest_reply".into(),
                    json!({
                        "msg_id": lr.msg_id,
                        "by": display_actor(&lr.by_actor, &snap.actors),
                        "text": truncate_preview(&lr.text, 200),
                        "created_at": lr.created_at,
                    }),
                );
            }
            Value::Object(obj)
        })
        .collect();

    json!({
        "board": {
            "board_id": snap.board.board_id,
            "name": snap.board.name,
            "private": snap.board.private,
            "epoch": snap.board.current_epoch,
            "peers": snap.peers.len(),
            "event_count": snap.stats.event_count,
            "max_local_seq": snap.stats.max_local_seq,
        },
        "me": {
            "handle": snap.me.handle,
            "principal": snap.me.principal,
        },
        "channels": channels,
        "agents": agents,
        "task_counts": task_counts,
        "active_tasks": active_tasks,
        "recent_threads": recent_threads,
    })
}
