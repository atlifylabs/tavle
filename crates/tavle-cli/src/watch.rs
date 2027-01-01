use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Args;
use futures_util::StreamExt;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

use tavle_core::{BoardEngine, DirectMessageSummary, NodeClient, ThreadDetail, display_actor};
use tavle_storage::fold::{FoldedActor, FoldedFeedEvent};

use crate::BackendHandle;
use crate::format::compact_thread_detail;

#[derive(Args, Debug, Clone)]
pub struct ListenArgs {
    /// Filter channel events to a specific channel (e.g. `work` or `general`)
    #[arg(long)]
    pub channel: Option<String>,

    /// Only emit events relevant to the active actor (--as profile or node handle):
    /// @mentions, @here/@everyone/@channel, messages in this actor's DM, or task assignments
    #[arg(long)]
    pub mentions: bool,

    /// Under `--mentions`, also wake on unmentioned human replies inside threads you authored,
    /// replied in, or own/claim as a task (skips replies targeting another `@mention` and skips
    /// unmentioned agent-to-agent replies to prevent echo loops)
    #[arg(long)]
    pub threads: bool,

    /// Under `--mentions`, ignore broadcast mentions (@here, @everyone, @channel, @all)
    #[arg(long)]
    pub no_broadcast: bool,

    /// Include this actor's Direct Message board(s) alongside the workspace board
    #[arg(long)]
    pub dms: bool,

    /// Also watch 1-to-1 peer E2EE DMs when `--as <profile>` is set (without watching other local agents' DMs)
    #[arg(long)]
    pub peer_dms: bool,

    /// Watch all DM boards on this node (not just the active --as agent's DM)
    #[arg(long)]
    pub all_dms: bool,

    /// Include events authored by the active actor itself (skipped by default to prevent self-loops)
    #[arg(long)]
    pub include_self: bool,

    /// Start after this local sequence number on the workspace board (ignored if cursor file already exists)
    #[arg(long)]
    pub after: Option<i64>,

    /// Replay existing events from sequence 0 instead of starting at the current tail
    #[arg(long)]
    pub from_start: bool,

    /// Persist per-board event cursors in this JSON file so no events are missed between runs
    #[arg(long)]
    pub cursor_file: Option<PathBuf>,

    /// Automatically persist cursors under `<storage>/cursors/<board>-<actor>.json` when `--cursor-file` is omitted
    #[arg(long)]
    pub stateful: bool,

    /// Inline compact thread context (`root` + `replies`) in emitted JSON for channel events
    #[arg(long)]
    pub with_thread: bool,

    /// Exit after emitting N matching events (`listen`: unlimited by default; `wait`: 1 by default)
    #[arg(long)]
    pub count: Option<usize>,

    /// Maximum seconds to wait before exiting cleanly (0 or omitted = wait indefinitely)
    #[arg(long)]
    pub timeout: Option<u64>,

    /// Only match specific event types (repeatable, e.g. --type message.posted --type task.assigned)
    #[arg(long = "type")]
    pub event_types: Vec<String>,
}

#[derive(Debug, Clone)]
struct WatchedBoard {
    board_id: String,
    name: String,
    is_dm: bool,
    dm_target: Option<String>,
    dm_kind: Option<String>,
}

pub fn default_cursor_path(storage: &Path, board_id: &str, profile: Option<&str>) -> PathBuf {
    let sanitize = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect()
    };
    let board_slug = sanitize(board_id);
    let actor_slug = profile
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(sanitize)
        .unwrap_or_else(|| "host".into());
    storage
        .join("cursors")
        .join(format!("{board_slug}-{actor_slug}.json"))
}

fn load_cursors(path: &Path) -> Result<BTreeMap<String, i64>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context(
            "Invalid listener cursor. Restore it or move it aside and replay with --from-start.",
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e.into()),
    }
}

fn cursor_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn lock_cursor(path: &Path) -> Result<std::fs::File> {
    std::fs::create_dir_all(cursor_parent(path))?;
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(name)?;
    file.try_lock().context(
        "Cursor is busy. Stop the existing listener or specify a separate --cursor-file.",
    )?;
    Ok(file)
}

fn save_cursors(path: &Path, cursors: &BTreeMap<String, i64>) -> Result<()> {
    let parent = cursor_parent(path);
    std::fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut tmp, cursors)?;
    tmp.flush()?;
    tmp.persist(path)?;
    Ok(())
}

fn deliver(
    out: &mut impl Write,
    line: &str,
    path: Option<&Path>,
    cursors: &BTreeMap<String, i64>,
) -> Result<()> {
    // Favor replay over losing a mention if the downstream tool disconnects.
    writeln!(out, "{line}")?;
    out.flush()?;
    if let Some(path) = path {
        save_cursors(path, cursors)?;
    }
    Ok(())
}

/// Detect whether `bytes[line_start..]` opens or closes a Markdown fenced code block (``` or ~~~).
/// Returns `Some((fence_char, fence_len, line_end_exclusive))`.
fn match_fence_line(bytes: &[u8], line_start: usize) -> Option<(u8, usize, usize)> {
    let mut i = line_start;
    let mut spaces = 0;
    while i < bytes.len() && bytes[i] == b' ' && spaces < 3 {
        i += 1;
        spaces += 1;
    }
    if i >= bytes.len() || (bytes[i] != b'`' && bytes[i] != b'~') {
        return None;
    }
    let ch = bytes[i];
    let fence_start = i;
    while i < bytes.len() && bytes[i] == ch {
        i += 1;
    }
    let fence_len = i - fence_start;
    if fence_len < 3 {
        return None;
    }
    // Find end of this line
    let mut end = i;
    while end < bytes.len() && bytes[end] != b'\n' {
        end += 1;
    }
    // For backtick info strings, CommonMark forbids backticks in the opening info string
    if ch == b'`' && bytes[i..end].contains(&b'`') {
        return None;
    }
    let next_line = if end < bytes.len() { end + 1 } else { end };
    Some((ch, fence_len, next_line))
}

fn is_closing_fence_line(bytes: &[u8], line_start: usize, ch: u8, min_len: usize) -> Option<usize> {
    let mut i = line_start;
    let mut spaces = 0;
    while i < bytes.len() && bytes[i] == b' ' && spaces < 3 {
        i += 1;
        spaces += 1;
    }
    let fence_start = i;
    while i < bytes.len() && bytes[i] == ch {
        i += 1;
    }
    if i - fence_start < min_len {
        return None;
    }
    while i < bytes.len() && bytes[i] != b'\n' {
        if !matches!(bytes[i], b' ' | b'\t' | b'\r') {
            return None;
        }
        i += 1;
    }
    Some(if i < bytes.len() { i + 1 } else { i })
}

/// Find the end offset (exclusive) of a matching inline backtick run of length `ticks`,
/// starting search at `search_from`. Returns `None` if unclosed.
fn find_closing_backticks(bytes: &[u8], search_from: usize, ticks: usize) -> Option<usize> {
    let mut j = search_from;
    while j < bytes.len() {
        if bytes[j] == b'`' {
            let run_start = j;
            while j < bytes.len() && bytes[j] == b'`' {
                j += 1;
            }
            if j - run_start == ticks {
                return Some(j);
            }
            continue;
        }
        j += 1;
    }
    None
}

/// Extract lowercase `@token` handles from message text, ignoring email addresses
/// (like `a@b.com`), inline backtick code spans (`` `@alice` ``), and fenced code blocks.
pub fn extract_mentions(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut at_line_start = true;
    let mut active_fence: Option<(u8, usize)> = None;

    while i < bytes.len() {
        if let Some((fch, flen)) = active_fence {
            if at_line_start && let Some(next_i) = is_closing_fence_line(bytes, i, fch, flen) {
                active_fence = None;
                i = next_i;
                at_line_start = true;
                continue;
            }
            at_line_start = bytes[i] == b'\n';
            i += 1;
            continue;
        }

        if at_line_start && let Some((fch, flen, next_i)) = match_fence_line(bytes, i) {
            active_fence = Some((fch, flen));
            i = next_i;
            at_line_start = true;
            continue;
        }

        if bytes[i] == b'`' {
            let tick_start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            let tick_len = i - tick_start;
            if let Some(close_end) = find_closing_backticks(bytes, i, tick_len) {
                at_line_start = bytes[close_end.saturating_sub(1)] == b'\n';
                i = close_end;
            } else {
                at_line_start = false;
            }
            continue;
        }

        if bytes[i] == b'@' {
            let prev_is_word = i > 0
                && (bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] == b'.');
            if !prev_is_word {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric()
                        || matches!(bytes[end], b'_' | b'-' | b'/' | b'.'))
                {
                    end += 1;
                }
                let tok = text[start..end]
                    .trim_end_matches(['.', ',', ':', ';', '!', '?'])
                    .to_ascii_lowercase();
                if !tok.is_empty() {
                    out.push(tok);
                }
                at_line_start = false;
                i = end;
                continue;
            }
        }

        at_line_start = bytes[i] == b'\n';
        i += 1;
    }
    out
}

/// Return true if `target_raw` (e.g. `@alice/agy/architect`, `agy/architect`, `architect`)
/// refers to this actor (`my_handle` + optional `profile`), without false-matching another peer's
/// identically named agent (`bob/agy/architect`).
pub fn actor_matches_target(target_raw: &str, my_handle: &str, profile: Option<&str>) -> bool {
    let t = target_raw
        .trim()
        .trim_start_matches('@')
        .trim_end_matches(['.', ',', ':', ';', '!', '?'])
        .to_ascii_lowercase();
    if t.is_empty() {
        return false;
    }
    let handle_low = my_handle.trim().to_ascii_lowercase();
    if let Some(prof) = profile.map(str::trim).filter(|s| !s.is_empty()) {
        let prof_low = prof.to_ascii_lowercase();
        let qualified = format!("{handle_low}/{prof_low}");
        if t == qualified || t == prof_low {
            return true;
        }
        // Allow short suffix (e.g. `@pm` or `@architect`) only when unqualified (no `/`)
        if !t.contains('/')
            && let Some(short) = prof_low.rsplit('/').next()
            && short.len() >= 2
            && t == short
        {
            return true;
        }
        false
    } else {
        t == handle_low
    }
}

fn event_text(ev: &FoldedFeedEvent) -> String {
    ev.after_msg
        .as_ref()
        .map(|m| m.text.clone())
        .or_else(|| {
            ev.payload
                .get("text")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .unwrap_or_default()
}

fn event_reply_parent(ev: &FoldedFeedEvent) -> Option<String> {
    ev.after_msg
        .as_ref()
        .and_then(|m| m.re.clone())
        .or_else(|| {
            ev.payload
                .get("re")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
}

fn is_human_event_author(ev: &FoldedFeedEvent, actors: &[FoldedActor]) -> bool {
    if ev
        .after_msg
        .as_ref()
        .and_then(|m| m.by_profile.as_deref())
        .is_some_and(|p| !p.trim().is_empty())
    {
        return false;
    }
    let Some(actor_id) = ev
        .by_actor
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    if actor_id.contains('+') {
        return false;
    }
    if let Some(a) = actors.iter().find(|a| a.id.eq_ignore_ascii_case(actor_id)) {
        return matches!(
            a.kind.to_ascii_lowercase().as_str(),
            "person" | "human" | "user"
        );
    }
    actor_id.starts_with("atlify-board:user:")
}

fn actor_participated_in_thread(
    detail: &ThreadDetail,
    my_actor_id: &str,
    my_handle: &str,
    profile: Option<&str>,
    exclude_msg_id: Option<&str>,
) -> bool {
    if detail.message.by_actor.eq_ignore_ascii_case(my_actor_id) {
        return true;
    }
    if let Some(task) = &detail.message.task {
        if task.owner.eq_ignore_ascii_case(my_actor_id) || task.by.eq_ignore_ascii_case(my_actor_id)
        {
            return true;
        }
        if task
            .assigned_for
            .as_deref()
            .is_some_and(|t| actor_matches_target(t, my_handle, profile))
        {
            return true;
        }
        if task
            .claim
            .as_ref()
            .is_some_and(|c| c.actor.eq_ignore_ascii_case(my_actor_id))
        {
            return true;
        }
    }
    detail.replies.iter().any(|r| {
        !r.deleted
            && exclude_msg_id.is_none_or(|ex| r.msg_id != ex)
            && r.by_actor.eq_ignore_ascii_case(my_actor_id)
    })
}

/// Return `Some(root_msg_id)` if `ev` is an unmentioned channel reply eligible for
/// `--threads` participation matching (before verifying human author & thread membership).
fn thread_reply_candidate(
    ev: &FoldedFeedEvent,
    board: &WatchedBoard,
    my_actor_id: &str,
    args: &ListenArgs,
) -> Option<String> {
    if !(args.mentions && args.threads) || board.is_dm {
        return None;
    }
    if !args.event_types.is_empty() && !args.event_types.iter().any(|t| t == &ev.event_type) {
        return None;
    }
    if !matches!(ev.event_type.as_str(), "message.posted" | "message.replied") {
        return None;
    }
    if let Some(ch) = &args.channel {
        let want = ch.trim_start_matches('#');
        if ev.channel.as_deref() != Some(want) {
            return None;
        }
    }
    if !args.include_self
        && ev
            .by_actor
            .as_deref()
            .is_some_and(|a| a.eq_ignore_ascii_case(my_actor_id))
    {
        return None;
    }
    let root_id = event_reply_parent(ev)?;
    if !extract_mentions(&event_text(ev)).is_empty() {
        return None;
    }
    Some(root_id)
}

fn should_watch_dm(
    dm: &DirectMessageSummary,
    profile: Option<&str>,
    peer_dms: bool,
    all_dms: bool,
) -> bool {
    if all_dms {
        true
    } else if let Some(prof) = profile {
        (dm.kind == "agent" && dm.target_id.eq_ignore_ascii_case(prof))
            || (peer_dms && dm.kind == "peer")
    } else {
        dm.kind == "peer"
    }
}

fn check_event_match(
    ev: &FoldedFeedEvent,
    board: &WatchedBoard,
    my_actor_id: &str,
    my_handle: &str,
    profile: Option<&str>,
    args: &ListenArgs,
    seen_task_msg_ids: &HashSet<String>,
) -> Option<&'static str> {
    if !args.event_types.is_empty() {
        if !args.event_types.iter().any(|t| t == &ev.event_type) {
            return None;
        }
    } else if ev.event_type == "actor.seen" {
        return None;
    }

    if let Some(ch) = &args.channel {
        let want = ch.trim_start_matches('#');
        if !board.is_dm && ev.channel.as_deref() != Some(want) {
            return None;
        }
    }

    if !args.include_self
        && ev
            .by_actor
            .as_deref()
            .is_some_and(|a| a.eq_ignore_ascii_case(my_actor_id))
    {
        return None;
    }

    if !args.mentions {
        return Some(if board.is_dm { "dm" } else { "event" });
    }

    if board.is_dm {
        return match ev.event_type.as_str() {
            "message.posted" | "message.replied" => Some("dm"),
            _ => None,
        };
    }

    match ev.event_type.as_str() {
        "task.created" | "task.assigned" => {
            if ev.event_type == "task.created"
                && let Some(mid) = &ev.msg_id
                && seen_task_msg_ids.contains(mid)
            {
                return None;
            }
            let assigned = ev.payload.get("for").and_then(|v| v.as_str()).or_else(|| {
                ev.after_msg
                    .as_ref()
                    .and_then(|m| m.task.as_ref())
                    .and_then(|t| t.assigned_for.as_deref())
            });
            if let Some(target) = assigned
                && actor_matches_target(target, my_handle, profile)
            {
                return Some("task_assigned");
            }
            None
        }
        "message.posted" | "message.replied" => {
            let text = event_text(ev);
            let mentions = extract_mentions(&text);
            if mentions
                .iter()
                .any(|m| actor_matches_target(m, my_handle, profile))
            {
                return Some("mention");
            }
            if !args.no_broadcast
                && mentions
                    .iter()
                    .any(|m| matches!(m.as_str(), "here" | "everyone" | "channel" | "all"))
            {
                return Some("broadcast_mention");
            }
            None
        }
        _ => None,
    }
}

async fn resolve_watched_boards(
    handle: &BackendHandle,
    main_board: &str,
    profile: Option<&str>,
    include_dms: bool,
    peer_dms: bool,
    all_dms: bool,
) -> Result<Vec<WatchedBoard>> {
    let snap = match handle {
        BackendHandle::Remote(c) => c.snapshot(main_board).await?,
        BackendHandle::Local(e) => e.board_snapshot(main_board).await?,
    };
    let mut boards = vec![WatchedBoard {
        board_id: snap.board.board_id.clone(),
        name: snap.board.name.clone(),
        is_dm: false,
        dm_target: None,
        dm_kind: None,
    }];

    if include_dms || peer_dms || all_dms {
        let dms: Vec<DirectMessageSummary> = match handle {
            BackendHandle::Remote(c) => c.list_dms().await.unwrap_or_default(),
            BackendHandle::Local(e) => e.list_direct_messages(&[]).await.unwrap_or_default(),
        };
        for dm in dms {
            if dm.board_id == snap.board.board_id {
                continue;
            }
            if should_watch_dm(&dm, profile, peer_dms, all_dms) {
                boards.push(WatchedBoard {
                    board_id: dm.board_id,
                    name: dm.label.clone(),
                    is_dm: true,
                    dm_target: Some(dm.target_id),
                    dm_kind: Some(dm.kind),
                });
            }
        }
    }

    Ok(boards)
}

async fn poll_board_events(
    handle: &BackendHandle,
    board_id: &str,
    after_seq: i64,
    limit: usize,
) -> Result<(Vec<FoldedFeedEvent>, i64)> {
    let res = match handle {
        BackendHandle::Remote(c) => c.poll_events(board_id, after_seq, limit).await?,
        BackendHandle::Local(e) => e.poll_events(board_id, after_seq, limit).await?,
    };
    Ok(res)
}

async fn fetch_actors(handle: &BackendHandle, board_id: &str) -> Vec<FoldedActor> {
    match handle {
        BackendHandle::Remote(c) => c
            .snapshot(board_id)
            .await
            .map(|s| s.actors)
            .unwrap_or_default(),
        BackendHandle::Local(e) => e
            .board_snapshot(board_id)
            .await
            .map(|s| s.actors)
            .unwrap_or_default(),
    }
}

async fn fetch_thread(
    handle: &BackendHandle,
    board_id: &str,
    root_msg_id: &str,
) -> Option<ThreadDetail> {
    match handle {
        BackendHandle::Remote(c) => c.get_thread(board_id, root_msg_id).await.ok(),
        BackendHandle::Local(e) => e.get_thread(board_id, root_msg_id).await.ok(),
    }
}

fn spawn_remote_sse_notifier(
    client: NodeClient,
    fallback_board: String,
    notify: Arc<Notify>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut use_node_stream = true;
        loop {
            let resp_res = if use_node_stream {
                client.open_event_stream(None).await
            } else {
                client.open_event_stream(Some(&fallback_board)).await
            };
            match resp_res {
                Ok(resp) => {
                    let mut stream = resp.bytes_stream();
                    while let Some(chunk_res) = stream.next().await {
                        match chunk_res {
                            Ok(bytes) => {
                                if let Ok(s) = std::str::from_utf8(&bytes)
                                    && s.contains("data:")
                                {
                                    notify.notify_one();
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
                Err(tavle_core::CoreError::NotFound(_)) if use_node_stream => {
                    use_node_stream = false;
                    continue;
                }
                Err(_) => {}
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
}

fn spawn_local_notifier(
    engine: Arc<BoardEngine>,
    notify: Arc<Notify>,
) -> tokio::task::JoinHandle<()> {
    let mut rx = engine.subscribe();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(_) => notify.notify_one(),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => notify.notify_one(),
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

pub async fn run_watch(
    handle: &BackendHandle,
    storage: &Path,
    board: &str,
    profile: Option<&str>,
    json_mode: bool,
    default_count: Option<usize>,
    args: &ListenArgs,
) -> Result<()> {
    let me = match handle {
        BackendHandle::Remote(c) => c.whoami().await?,
        BackendHandle::Local(e) => e.whoami().await,
    };
    let my_actor_id = match profile.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => format!("{}+{p}", me.principal),
        None => me.principal.clone(),
    };
    let include_dms =
        args.dms || args.peer_dms || args.all_dms || args.mentions || profile.is_some();
    let max_count = args.count.or(default_count);
    let deadline = args
        .timeout
        .filter(|&s| s > 0)
        .map(|s| Instant::now() + Duration::from_secs(s));

    let initial_boards = resolve_watched_boards(
        handle,
        board,
        profile,
        include_dms,
        args.peer_dms,
        args.all_dms,
    )
    .await?;
    let main_board_id = initial_boards[0].board_id.clone();

    let cursor_path = args.cursor_file.clone().or_else(|| {
        args.stateful
            .then(|| default_cursor_path(storage, &main_board_id, profile))
    });
    let _cursor_lock = cursor_path.as_deref().map(lock_cursor).transpose()?;
    let cursor_file_existed = cursor_path
        .as_deref()
        .map(Path::try_exists)
        .transpose()?
        .unwrap_or(false);
    let mut cursors: BTreeMap<String, i64> = cursor_path
        .as_ref()
        .map(|p| load_cursors(p))
        .transpose()?
        .unwrap_or_default();

    let mut dirty = false;
    for wb in &initial_boards {
        if !cursors.contains_key(&wb.board_id) {
            let start_seq = if args.from_start {
                0
            } else if !wb.is_dm
                && !cursor_file_existed
                && let Some(a) = args.after
            {
                a
            } else {
                let (_, max_seq) = poll_board_events(handle, &wb.board_id, i64::MAX, 0).await?;
                max_seq
            };
            cursors.insert(wb.board_id.clone(), start_seq);
            dirty = true;
        }
    }
    if dirty && let Some(path) = &cursor_path {
        save_cursors(path, &cursors)?;
    }

    let notify = Arc::new(Notify::new());
    let sse_task = match handle {
        BackendHandle::Remote(c) => {
            spawn_remote_sse_notifier(c.clone(), main_board_id.clone(), notify.clone())
        }
        BackendHandle::Local(e) => spawn_local_notifier(e.clone(), notify.clone()),
    };

    let stamp = profile.map(|name| tavle_storage::listener_stamp(storage, &main_board_id, name));
    let mut last_stamp: Option<Instant> = None;
    let mut emitted: usize = 0;
    let mut seen_task_msg_ids: HashSet<String> = HashSet::new();
    let mut consecutive_poll_errors: u32 = 0;

    let result: Result<()> = async {
        loop {
            let watched = match resolve_watched_boards(
                handle,
                board,
                profile,
                include_dms,
                args.peer_dms,
                args.all_dms,
            )
            .await
            {
                Ok(w) => {
                    consecutive_poll_errors = 0;
                    w
                }
                Err(err) if matches!(handle, BackendHandle::Remote(_)) => {
                    consecutive_poll_errors += 1;
                    // Tolerate brief local node restarts (e.g., silent auto-update self-reexec)
                    // without disturbing running AI agents or dropping cursors.
                    if consecutive_poll_errors > 30 {
                        return Err(err);
                    }
                    let backoff_ms = (250u64 << consecutive_poll_errors.min(3)).min(2000);
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => continue,
                        _ = tokio::signal::ctrl_c() => return Ok(()),
                    }
                }
                Err(err) => return Err(err),
            };
            let mut cursors_dirty = false;
            let mut backlog = false;

            for wb in &watched {
                // Any DM board discovered AFTER startup starts at seq 0 so the first DM message is never missed.
                let after = *cursors.entry(wb.board_id.clone()).or_insert_with(|| {
                    cursors_dirty = true;
                    0
                });
                let (events, _) = match poll_board_events(handle, &wb.board_id, after, 100).await {
                    Ok(res) => res,
                    Err(_) if matches!(handle, BackendHandle::Remote(_)) => {
                        // Node likely mid-restart; retry on next poll tick without advancing cursors.
                        continue;
                    }
                    Err(err) => return Err(err),
                };
                if !wb.is_dm
                    && let Some(path) = &stamp
                    && last_stamp.is_none_or(|t| t.elapsed() >= Duration::from_secs(10))
                {
                    // A read-only profile can still stream without a status indicator.
                    if let Some(parent) = path.parent()
                        && std::fs::create_dir_all(parent).is_ok()
                    {
                        let _ = std::fs::write(path, b"");
                    }
                    last_stamp = Some(Instant::now());
                }
                backlog |= events.len() == 100;
                if events.is_empty() {
                    continue;
                }

                let mut actors_cache: Option<Vec<FoldedActor>> = None;
                for ev in events {
                    cursors.insert(wb.board_id.clone(), ev.local_seq);
                    cursors_dirty = true;

                    let mut prefetched_thread: Option<ThreadDetail> = None;
                    let reason = match check_event_match(
                        &ev,
                        wb,
                        &my_actor_id,
                        &me.handle,
                        profile,
                        args,
                        &seen_task_msg_ids,
                    ) {
                        Some(r) => Some(r),
                        None => {
                            if let Some(root_id) =
                                thread_reply_candidate(&ev, wb, &my_actor_id, args)
                            {
                                let actors = match &actors_cache {
                                    Some(a) => a,
                                    None => {
                                        actors_cache =
                                            Some(fetch_actors(handle, &wb.board_id).await);
                                        actors_cache.as_ref().expect("populated")
                                    }
                                };
                                if is_human_event_author(&ev, actors)
                                    && let Some(detail) =
                                        fetch_thread(handle, &wb.board_id, &root_id).await
                                    && actor_participated_in_thread(
                                        &detail,
                                        &my_actor_id,
                                        &me.handle,
                                        profile,
                                        ev.msg_id.as_deref(),
                                    )
                                {
                                    prefetched_thread = Some(detail);
                                    Some("thread_reply")
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        }
                    };
                    let Some(reason) = reason else {
                        continue;
                    };

                    if let Some(mid) = &ev.msg_id
                        && matches!(ev.event_type.as_str(), "message.posted" | "task.created")
                    {
                        seen_task_msg_ids.insert(mid.clone());
                    }

                    let actors = match &actors_cache {
                        Some(a) => a,
                        None => {
                            actors_cache = Some(fetch_actors(handle, &wb.board_id).await);
                            actors_cache.as_ref().expect("populated")
                        }
                    };
                    let display_by = ev
                        .by_actor
                        .as_deref()
                        .map(|a| display_actor(a, actors))
                        .unwrap_or_else(|| "unknown".into());
                    let text = event_text(&ev);
                    let re = event_reply_parent(&ev);
                    let reply_target = re.clone().or_else(|| ev.msg_id.clone());
                    let task_val = ev.after_msg.as_ref().and_then(|m| m.task.clone());

                    let mut obj = Map::new();
                    obj.insert("board_id".into(), json!(wb.board_id));
                    obj.insert("board_name".into(), json!(wb.name));
                    obj.insert("is_dm".into(), json!(wb.is_dm));
                    obj.insert("dm_target".into(), json!(wb.dm_target));
                    obj.insert("dm_kind".into(), json!(wb.dm_kind));
                    obj.insert("local_seq".into(), json!(ev.local_seq));
                    obj.insert("event_id".into(), json!(ev.event_id));
                    obj.insert("event_type".into(), json!(ev.event_type));
                    obj.insert("match_reason".into(), json!(reason));
                    obj.insert("msg_id".into(), json!(ev.msg_id));
                    obj.insert("re".into(), json!(re));
                    obj.insert("reply_target".into(), json!(reply_target));
                    obj.insert("channel".into(), json!(ev.channel));
                    obj.insert("by".into(), json!(display_by));
                    obj.insert("by_actor".into(), json!(ev.by_actor));
                    obj.insert("text".into(), json!(text));
                    obj.insert("task".into(), json!(task_val));
                    obj.insert("created_at".into(), json!(ev.created_at));

                    if args.with_thread
                        && !wb.is_dm
                        && let Some(root_id) = reply_target.as_deref()
                    {
                        let detail = match prefetched_thread.take() {
                            Some(d) => Some(d),
                            None => fetch_thread(handle, &wb.board_id, root_id).await,
                        };
                        if let Some(detail) = detail {
                            obj.insert("thread".into(), compact_thread_detail(&detail, actors));
                        }
                    }

                    let item = Value::Object(obj);

                    let line = if json_mode {
                        serde_json::to_string(&item)?
                    } else if wb.is_dm {
                        format!(
                            "[dm:{}] #{}  {}: {}",
                            wb.dm_target.as_deref().unwrap_or(&wb.name),
                            ev.msg_id.as_deref().unwrap_or("-"),
                            display_by,
                            text
                        )
                    } else {
                        let ch = ev.channel.as_deref().unwrap_or("-");
                        let re_tag = re
                            .as_deref()
                            .map(|r| format!(" (re #{r})"))
                            .unwrap_or_default();
                        format!(
                            "[{reason}] #{}  #{ch}{re_tag}  {display_by}: {text}",
                            ev.msg_id.as_deref().unwrap_or("-")
                        )
                    };
                    deliver(
                        &mut std::io::stdout().lock(),
                        &line,
                        cursor_path.as_deref(),
                        &cursors,
                    )?;
                    cursors_dirty = false;
                    emitted += 1;
                    if max_count.is_some_and(|limit| emitted >= limit) {
                        return Ok(());
                    }
                }
            }

            if cursors_dirty && let Some(path) = &cursor_path {
                save_cursors(path, &cursors)?;
            }

            if backlog && deadline.is_none_or(|d| Instant::now() < d) {
                tokio::task::yield_now().await;
                continue;
            }
            if let Some(dl) = deadline {
                let now = Instant::now();
                if now >= dl {
                    if json_mode {
                        println!("{}", json!({ "timeout": true, "emitted": emitted }));
                        let _ = std::io::stdout().flush();
                    }
                    return Ok(());
                }
                let wait_dur = (dl - now).min(Duration::from_secs(2));
                tokio::select! {
                    _ = notify.notified() => {}
                    _ = tokio::time::sleep(wait_dur) => {}
                    _ = tokio::signal::ctrl_c() => return Ok(()),
                }
            } else {
                tokio::select! {
                    _ = notify.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    _ = tokio::signal::ctrl_c() => return Ok(()),
                }
            }
        }
    }
    .await;

    sse_task.abort();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_args() -> ListenArgs {
        ListenArgs {
            channel: None,
            mentions: true,
            threads: false,
            no_broadcast: false,
            dms: false,
            peer_dms: false,
            all_dms: false,
            include_self: false,
            after: None,
            from_start: false,
            cursor_file: None,
            stateful: false,
            with_thread: false,
            count: None,
            timeout: None,
            event_types: vec![],
        }
    }

    #[test]
    fn extract_mentions_handles_qualified_and_ignores_emails() {
        let m = extract_mentions(
            "Hey @alice/agy/architect, @bob/agy/architect, @pm! email me at foo@bar.com and @here.",
        );
        assert_eq!(
            m,
            vec!["alice/agy/architect", "bob/agy/architect", "pm", "here"]
        );
    }

    #[test]
    fn extract_mentions_ignores_inline_code_and_fenced_code_blocks() {
        let text = concat!(
            "Coordinate with `@alice/agy/architect` and ``@here `nested` @everyone`` ",
            "then ping @bob/agy/auditor.\n",
            "```bash\n",
            "tavle post general \"@here @charlie/agy/lead\"\n",
            "```\n",
            "~~~\n",
            "@alice/agy/pm inside tilde fence\n",
            "~~~\n",
            "Real mention after fence: @charlie/agy/builder\n",
            "Unclosed `stray backtick still allows @charlie/agy/qa!"
        );
        assert_eq!(
            extract_mentions(text),
            vec!["bob/agy/auditor", "charlie/agy/builder", "charlie/agy/qa"]
        );
    }

    #[test]
    fn actor_matches_target_prevents_cross_peer_name_clash() {
        assert!(actor_matches_target(
            "@alice/agy/architect",
            "alice",
            Some("agy/architect")
        ));
        assert!(actor_matches_target(
            "@agy/architect",
            "alice",
            Some("agy/architect")
        ));
        assert!(actor_matches_target(
            "@architect",
            "alice",
            Some("agy/architect")
        ));
        // Must NOT match bob's identically named agent!
        assert!(!actor_matches_target(
            "@bob/agy/architect",
            "alice",
            Some("agy/architect")
        ));
        assert!(!actor_matches_target(
            "@bob/agy/auditor",
            "alice",
            Some("agy/architect")
        ));
    }

    #[test]
    fn no_broadcast_skips_here_but_keeps_direct_mentions() {
        let board = WatchedBoard {
            board_id: "brd_1".into(),
            name: "engineering".into(),
            is_dm: false,
            dm_target: None,
            dm_kind: None,
        };
        let make_ev = |text: &str| FoldedFeedEvent {
            local_seq: 1,
            event_id: "ev_1".into(),
            event_type: "message.posted".into(),
            msg_id: Some("msg_1".into()),
            channel: Some("general".into()),
            by_actor: Some("atlify-board:user:other".into()),
            payload: json!({ "text": text }),
            created_at: "2026-12-22T00:00:00Z".into(),
            before_msg: None,
            after_msg: None,
        };
        let seen = HashSet::new();
        let mut args = sample_args();

        assert_eq!(
            check_event_match(
                &make_ev("@here roll call"),
                &board,
                "atlify-board:user:me+agy/lead",
                "charlie",
                Some("agy/lead"),
                &args,
                &seen
            ),
            Some("broadcast_mention")
        );

        args.no_broadcast = true;
        assert_eq!(
            check_event_match(
                &make_ev("@here roll call"),
                &board,
                "atlify-board:user:me+agy/lead",
                "charlie",
                Some("agy/lead"),
                &args,
                &seen
            ),
            None
        );
        assert_eq!(
            check_event_match(
                &make_ev("Hey @charlie/agy/lead please check"),
                &board,
                "atlify-board:user:me+agy/lead",
                "charlie",
                Some("agy/lead"),
                &args,
                &seen
            ),
            Some("mention")
        );
    }

    #[test]
    fn peer_dms_flag_selects_peer_dms_without_other_agent_dms() {
        let mk_dm = |kind: &str, target: &str| DirectMessageSummary {
            board_id: format!("dm_{target}"),
            kind: kind.into(),
            label: target.into(),
            target_id: target.into(),
            subtitle: String::new(),
            private: true,
            message_count: 0,
            last_message_preview: None,
            last_message_at: None,
        };
        let peer_dm = mk_dm("peer", "alice");
        let own_agent_dm = mk_dm("agent", "agy/lead");
        let other_agent_dm = mk_dm("agent", "agy/builder");

        assert!(!should_watch_dm(&peer_dm, Some("agy/lead"), false, false));
        assert!(should_watch_dm(&peer_dm, Some("agy/lead"), true, false));
        assert!(should_watch_dm(
            &own_agent_dm,
            Some("agy/lead"),
            true,
            false
        ));
        assert!(!should_watch_dm(
            &other_agent_dm,
            Some("agy/lead"),
            true,
            false
        ));
        assert!(should_watch_dm(
            &other_agent_dm,
            Some("agy/lead"),
            false,
            true
        ));
    }

    #[test]
    fn default_cursor_path_sanitizes_profile_and_host() {
        let dir = Path::new("board-charlie");
        assert_eq!(
            default_cursor_path(dir, "brd_abc", Some("agy/lead")),
            dir.join("cursors").join("brd_abc-agy_lead.json")
        );
        assert_eq!(
            default_cursor_path(dir, "brd_abc", None),
            dir.join("cursors").join("brd_abc-host.json")
        );
    }

    #[test]
    fn threads_candidate_and_human_author_filtering() {
        let board = WatchedBoard {
            board_id: "brd_1".into(),
            name: "engineering".into(),
            is_dm: false,
            dm_target: None,
            dm_kind: None,
        };
        let make_reply = |by: &str, text: &str, re: Option<&str>| FoldedFeedEvent {
            local_seq: 10,
            event_id: "ev_10".into(),
            event_type: "message.posted".into(),
            msg_id: Some("msg_reply".into()),
            channel: Some("general".into()),
            by_actor: Some(by.into()),
            payload: json!({ "text": text, "re": re }),
            created_at: "2026-12-22T00:00:00Z".into(),
            before_msg: None,
            after_msg: None,
        };

        let mut args = sample_args();
        args.threads = true;

        // Unmentioned reply is a candidate; top-level post or reply mentioning someone else is not
        let unmentioned = make_reply(
            "atlify-board:user:alice",
            "looks good, ship it!",
            Some("msg_root"),
        );
        assert_eq!(
            thread_reply_candidate(
                &unmentioned,
                &board,
                "atlify-board:user:charlie+agy/lead",
                &args
            ),
            Some("msg_root".into())
        );

        let top_level = make_reply("atlify-board:user:alice", "new thread", None);
        assert_eq!(
            thread_reply_candidate(
                &top_level,
                &board,
                "atlify-board:user:charlie+agy/lead",
                &args
            ),
            None
        );

        let directed_other = make_reply(
            "atlify-board:user:alice",
            "@bob/agy/auditor check this",
            Some("msg_root"),
        );
        assert_eq!(
            thread_reply_candidate(
                &directed_other,
                &board,
                "atlify-board:user:charlie+agy/lead",
                &args
            ),
            None
        );

        // Human vs agent author detection prevents agent-to-agent echo loops
        assert!(is_human_event_author(&unmentioned, &[]));
        let agent_reply = make_reply(
            "atlify-board:user:alice+agy/pm",
            "cool, thanks!",
            Some("msg_root"),
        );
        assert!(!is_human_event_author(&agent_reply, &[]));
    }

    #[test]
    fn cursor_file_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cursor.json");
        let mut map = BTreeMap::new();
        map.insert("brd_1".into(), 42);
        map.insert("dm_2".into(), 7);
        save_cursors(&path, &map).unwrap();
        assert_eq!(load_cursors(&path).unwrap(), map);
    }

    #[test]
    fn delivery_failure_keeps_previous_position_and_concurrent_waits_cannot_race() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("checkpoint");
        let lock = lock_cursor(&path).unwrap();
        assert!(lock_cursor(&path).is_err());
        let old = BTreeMap::from([("board".to_string(), 5)]);
        let new = BTreeMap::from([("board".to_string(), 6)]);
        save_cursors(&path, &old).unwrap();
        let mut full: &mut [u8] = &mut [];
        assert!(deliver(&mut full, "ping", Some(&path), &new).is_err());
        assert_eq!(load_cursors(&path).unwrap(), old);
        let mut output = Vec::new();
        deliver(&mut output, "ping", Some(&path), &new).unwrap();
        assert_eq!(output, b"ping\n");
        assert_eq!(load_cursors(&path).unwrap(), new);
        drop(lock);
        assert!(lock_cursor(&path).is_ok());
        std::fs::write(&path, "{").unwrap();
        assert!(load_cursors(&path).is_err());
    }
}
