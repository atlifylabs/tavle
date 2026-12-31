use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};

use atlify_board_identity::{DelegationGrant, DelegationKind, IdentityKeypair, PeerBootstrap};
use atlify_board_protocol::{HlcClock, WireEnvelope};
use atlify_board_storage::{BoardPeer, IngestOutcome, LocalWatcherRecord, WatcherMatchRecord};
use atlify_board_sync::{QuorumCommand, QuorumError, run_quorum_command};

use crate::state::{DaemonState, TaskConsistencyMode, TypingEntry};

pub const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn build_ipc_router(state: Arc<DaemonState>) -> Router {
    Router::new()
        // System & diagnostics
        .route("/v1/health", get(health))
        .route("/v1/doctor", get(doctor))
        .route("/v1/shutdown", post(shutdown))
        // Identity & delegations
        .route("/v1/identity", get(get_identity))
        .route("/v1/identity/delegate", post(create_delegation))
        .route("/v1/identity/backup", post(backup_identity))
        .route("/v1/identity/rotate", post(rotate_identity))
        // Boards, invites, membership, sync, export/import
        .route("/v1/boards", get(list_boards).post(create_board))
        .route("/v1/boards/join", post(join_board))
        .route("/v1/boards/import", post(import_board))
        .route("/v1/boards/{board}/invite", post(invite_board))
        .route("/v1/boards/{board}/revoke", post(revoke_member))
        .route("/v1/boards/{board}/members", get(list_members))
        .route("/v1/boards/{board}/peers", get(list_peers).post(add_peer))
        .route("/v1/boards/{board}/sync", post(sync_board))
        .route("/v1/boards/{board}/export", get(export_board))
        .route("/v1/boards/{board}/rebuild", post(rebuild_board))
        // Event log, snapshots, long-poll feed, FTS search
        .route("/v1/boards/{board}/snapshot", get(board_snapshot))
        .route("/v1/boards/{board}/commit", post(commit_events))
        .route("/v1/boards/{board}/ingest", post(ingest_raw_envelope))
        .route("/v1/boards/{board}/events/wait", get(wait_board_events))
        .route("/v1/boards/{board}/search", get(search_board))
        // Content-addressed iroh-blobs attachments
        .route("/v1/boards/{board}/blobs", post(upload_blob))
        .route("/v1/boards/{board}/blobs/{id}", get(download_blob))
        // Ephemeral typing over gossip
        .route(
            "/v1/boards/{board}/typing",
            get(list_typing).post(post_typing).delete(delete_typing),
        )
        // Strict mode quorum coordination
        .route("/v1/boards/{board}/quorum", post(quorum_exec))
        // Durable watchers
        .route(
            "/v1/boards/{board}/watchers",
            get(list_watchers).post(upsert_watcher),
        )
        .route(
            "/v1/boards/{board}/watchers/matches",
            get(lease_matches).post(enqueue_match),
        )
        .route(
            "/v1/boards/{board}/watchers/matches/{id}/ack",
            post(ack_match),
        )
        // Durable sync inbox
        .route(
            "/v1/boards/{board}/sync-inbox/{key}",
            get(list_sync_inbox).post(push_sync_inbox),
        )
        .route(
            "/v1/boards/{board}/sync-inbox/{key}/next",
            get(next_sync_inbox),
        )
        .route(
            "/v1/boards/{board}/sync-inbox/{key}/{id}/ack",
            post(ack_sync_inbox),
        )
        // Durable personal inbox KV/state persistence
        .route(
            "/v1/boards/{board}/inbox-state",
            get(get_inbox_state).post(put_inbox_state),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state)
}

async fn auth_middleware(
    State(state): State<Arc<DaemonState>>,
    request: Request,
    next: Next,
) -> Response {
    if !state.ipc_token.is_empty() {
        let header_tok = request
            .headers()
            .get("x-atlify-board-token")
            .and_then(|v| v.to_str().ok())
            .or_else(|| {
                request
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.strip_prefix("Bearer "))
            });
        if header_tok != Some(state.ipc_token.as_str()) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(
                    json!({ "error": { "code": "unauthorized", "message": "invalid ipc token" } }),
                ),
            )
                .into_response();
        }
    }
    next.run(request).await
}

fn err_resp(status: StatusCode, code: &str, msg: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "error": { "code": code, "message": msg.into() } })),
    )
        .into_response()
}

async fn health(State(state): State<Arc<DaemonState>>) -> Response {
    let id = state.identity.read().await;
    let quorum: Vec<String> = state
        .quorum_peers
        .read()
        .await
        .iter()
        .map(|p| p.to_string())
        .collect();
    Json(json!({
        "ok": true,
        "version": DAEMON_VERSION,
        "protocol_version": 1,
        "pid": std::process::id(),
        "handle": id.handle,
        "pubkey": id.keypair.public_key_hex(),
        "principal_id": id.principal_id(),
        "endpoint_id": state.network.endpoint_id().map(|e| e.to_string()),
        "bootstrap": state.network.local_bootstrap(),
        "network_enabled": state.network.config.enabled,
        "relay_mode": state.network.config.relay_mode,
        "discovery": state.network.config.discovery,
        "task_mode": state.task_mode,
        "quorum_peers": quorum,
        "replica": state.replica,
        "blind": state.blind,
    }))
    .into_response()
}

async fn doctor(State(state): State<Arc<DaemonState>>) -> Response {
    let id = state.identity.read().await;
    let boards = state.storage.list_boards().unwrap_or_default();
    let mut board_checks = Vec::new();
    for b in &boards {
        let stats = state.storage.board_sync_stats(&b.board_id).ok();
        let peers = state
            .storage
            .list_peers(Some(&b.board_id))
            .unwrap_or_default();
        board_checks.push(json!({
            "board_id": b.board_id,
            "name": b.name,
            "private": b.private,
            "epoch": b.current_epoch,
            "blind_replica": b.blind_replica,
            "stats": stats,
            "peer_count": peers.len(),
        }));
    }
    let sqlite_ok = state
        .storage
        .with_conn(|c| {
            let ok: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
            Ok(ok == "ok")
        })
        .unwrap_or(false);

    Json(json!({
        "ok": sqlite_ok,
        "version": DAEMON_VERSION,
        "storage_dir": state.storage_dir,
        "sqlite_integrity": sqlite_ok,
        "identity": {
            "path": id.path,
            "kind": id.kind,
            "handle": id.handle,
            "pubkey": id.keypair.public_key_hex(),
            "principal_id": id.principal_id(),
            "rotations": id.rotations.len(),
        },
        "network": {
            "enabled": state.network.config.enabled,
            "endpoint_id": state.network.endpoint_id().map(|e| e.to_string()),
            "relay_mode": state.network.config.relay_mode,
            "discovery": state.network.config.discovery,
            "bootstrap": state.network.local_bootstrap(),
        },
        "task_mode": state.task_mode,
        "boards": board_checks,
    }))
    .into_response()
}

async fn shutdown(State(state): State<Arc<DaemonState>>) -> Response {
    state.shutting_down.store(true, Ordering::Relaxed);
    let _ = state.shutdown_tx.send(());
    Json(json!({ "ok": true })).into_response()
}

async fn get_identity(State(state): State<Arc<DaemonState>>) -> Response {
    let id = state.identity.read().await;
    Json(json!({
        "kind": id.kind,
        "handle": id.handle,
        "pubkey": id.keypair.public_key_hex(),
        "principal_id": id.principal_id(),
        "endpoint_id": state.network.endpoint_id().map(|e| e.to_string()),
        "bootstrap": state.network.local_bootstrap(),
        "delegation": id.delegation,
        "rotations": id.rotations,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct DelegateReq {
    delegate_pubkey: Option<String>,
    kind: Option<DelegationKind>,
    profile: Option<String>,
    board_id: Option<String>,
    can: Option<BTreeMap<String, Vec<String>>>,
    expires_in_s: Option<u64>,
}

async fn create_delegation(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<DelegateReq>,
) -> Response {
    let id = state.identity.read().await;
    let now_ms = HlcClock::now_ms();
    let (generated_secret, delegate_pubkey) = match req.delegate_pubkey {
        Some(pk) => (None, pk),
        None => {
            let kp = IdentityKeypair::generate();
            (Some(kp.secret_key_hex()), kp.public_key_hex())
        }
    };
    let can = req.can.unwrap_or_else(|| {
        BTreeMap::from([(
            "*".into(),
            vec!["read".into(), "post".into(), "react".into(), "label".into()],
        )])
    });
    let expires_at_ms = req.expires_in_s.map(|s| now_ms.saturating_add(s * 1000));
    match DelegationGrant::issue(
        &id.keypair,
        id.handle.clone(),
        delegate_pubkey,
        req.kind.unwrap_or(DelegationKind::Agent),
        req.profile,
        req.board_id,
        can,
        now_ms,
        expires_at_ms,
    ) {
        Ok(grant) => {
            let token = grant.encode_token().unwrap_or_default();
            Json(json!({
                "delegation": grant,
                "token": token,
                "delegate_secret_key": generated_secret,
            }))
            .into_response()
        }
        Err(e) => err_resp(StatusCode::BAD_REQUEST, "delegation_failed", e.to_string()),
    }
}

#[derive(Deserialize)]
struct BackupReq {
    passphrase: String,
}

async fn backup_identity(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<BackupReq>,
) -> Response {
    let id = state.identity.read().await;
    match id.export_backup(&req.passphrase) {
        Ok(bundle) => Json(json!({ "bundle": bundle })).into_response(),
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "backup_failed",
            e.to_string(),
        ),
    }
}

async fn rotate_identity(State(state): State<Arc<DaemonState>>) -> Response {
    let now_ms = HlcClock::now_ms();
    let proof = {
        let mut id = state.identity.write().await;
        match id.rotate(now_ms) {
            Ok(p) => p,
            Err(e) => {
                return err_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "rotate_failed",
                    e.to_string(),
                );
            }
        }
    };
    // Emit identity.rotated across all local boards
    if let Ok(boards) = state.storage.list_boards() {
        for b in boards {
            let _ = state
                .commit_events(
                    &b.board_id,
                    vec![(
                        "identity.rotated".into(),
                        json!({ "proof": proof }),
                        None,
                        None,
                    )],
                )
                .await;
        }
    }
    Json(json!({ "proof": proof })).into_response()
}

async fn list_boards(State(state): State<Arc<DaemonState>>) -> Response {
    match state.storage.list_boards() {
        Ok(boards) => {
            let enriched: Vec<Value> = boards
                .into_iter()
                .map(|b| {
                    let stats = state.storage.board_sync_stats(&b.board_id).ok();
                    json!({ "board": b, "stats": stats })
                })
                .collect();
            Json(json!({ "boards": enriched })).into_response()
        }
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            e.to_string(),
        ),
    }
}

#[derive(Deserialize)]
struct CreateBoardReq {
    name: String,
    private: Option<bool>,
    revocation_policy: Option<String>,
}

async fn create_board(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<CreateBoardReq>,
) -> Response {
    match state
        .ensure_board(
            &req.name,
            req.private.unwrap_or(true),
            req.revocation_policy.as_deref(),
        )
        .await
    {
        Ok(board) => Json(json!({ "board": board })).into_response(),
        Err(e) => err_resp(
            StatusCode::BAD_REQUEST,
            "create_board_failed",
            e.to_string(),
        ),
    }
}

#[derive(Deserialize)]
struct InviteReq {
    can: Option<BTreeMap<String, Vec<String>>>,
    expires_in_s: Option<u64>,
    invitee_pubkey: Option<String>,
}

async fn invite_board(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
    Json(req): Json<InviteReq>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    match state
        .create_invite(
            &board.board_id,
            req.can,
            req.expires_in_s,
            req.invitee_pubkey,
        )
        .await
    {
        Ok((details, ticket)) => {
            Json(json!({ "ticket": ticket, "details": details })).into_response()
        }
        Err(e) => err_resp(StatusCode::BAD_REQUEST, "invite_failed", e.to_string()),
    }
}

#[derive(Deserialize)]
struct JoinReq {
    ticket: String,
    blind: Option<bool>,
}

async fn join_board(State(state): State<Arc<DaemonState>>, Json(req): Json<JoinReq>) -> Response {
    let blind = req.blind.unwrap_or(state.blind);
    match state.join_by_ticket(&req.ticket, blind).await {
        Ok((board, sync_results)) => {
            Json(json!({ "board": board, "sync": sync_results })).into_response()
        }
        Err(e) => err_resp(StatusCode::BAD_REQUEST, "join_failed", e.to_string()),
    }
}

#[derive(Deserialize)]
struct RevokeReq {
    pubkey: String,
}

async fn revoke_member(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
    Json(req): Json<RevokeReq>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    match state.revoke_member(&board.board_id, &req.pubkey).await {
        Ok(new_epoch) => Json(json!({ "ok": true, "epoch": new_epoch })).into_response(),
        Err(e) => err_resp(StatusCode::BAD_REQUEST, "revoke_failed", e.to_string()),
    }
}

async fn list_members(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    match state.storage.get_members(&board.board_id) {
        Ok(members) => Json(json!({ "members": members })).into_response(),
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            e.to_string(),
        ),
    }
}

async fn list_peers(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let peers = state
        .storage
        .list_peers(Some(&board.board_id))
        .unwrap_or_default();
    let stats = state.storage.board_sync_stats(&board.board_id).ok();
    Json(json!({ "peers": peers, "stats": stats })).into_response()
}

#[derive(Deserialize)]
struct AddPeerReq {
    endpoint_id: String,
    relay_url: Option<String>,
    direct_addrs: Option<Vec<String>>,
    quorum: Option<bool>,
}

async fn add_peer(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
    Json(req): Json<AddPeerReq>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let boot = PeerBootstrap {
        endpoint_id: req.endpoint_id.clone(),
        relay_url: req.relay_url.clone(),
        direct_addrs: req.direct_addrs.clone().unwrap_or_default(),
    };
    let ep = match state.network.add_peer_bootstrap(&boot) {
        Ok(pk) => pk,
        Err(e) => return err_resp(StatusCode::BAD_REQUEST, "invalid_peer", e.to_string()),
    };
    let _ = state.storage.upsert_peer(&BoardPeer {
        board_id: board.board_id.clone(),
        endpoint_id: boot.endpoint_id,
        relay_url: boot.relay_url,
        direct_addrs: boot.direct_addrs,
        last_seen_ms: HlcClock::now_ms(),
        last_sync_ms: 0,
    });
    let _ = state
        .network
        .ensure_board_topic(&board.board_id, vec![ep])
        .await;
    if req.quorum.unwrap_or(false) {
        let mut qp = state.quorum_peers.write().await;
        if !qp.contains(&ep) {
            qp.push(ep);
        }
    }
    Json(json!({ "ok": true, "endpoint_id": ep.to_string() })).into_response()
}

async fn sync_board(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    match state.sync_board(&board.board_id).await {
        Ok(results) => {
            let stats = state.storage.board_sync_stats(&board.board_id).ok();
            Json(json!({ "results": results, "stats": stats })).into_response()
        }
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "sync_failed",
            e.to_string(),
        ),
    }
}

async fn export_board(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    match state.storage.export_board_bundle(&board.board_id) {
        Ok(bundle) => Json(bundle).into_response(),
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "export_failed",
            e.to_string(),
        ),
    }
}

async fn import_board(
    State(state): State<Arc<DaemonState>>,
    Json(bundle): Json<Value>,
) -> Response {
    let kp = state.identity_keypair().await;
    match state.storage.import_board_bundle(&bundle, Some(&kp)) {
        Ok((board_id, applied)) => {
            let _ = state.network.ensure_board_topic(&board_id, vec![]).await;
            let _ = state.board_events_tx.send(board_id.clone());
            Json(json!({ "board_id": board_id, "applied": applied })).into_response()
        }
        Err(e) => err_resp(StatusCode::BAD_REQUEST, "import_failed", e.to_string()),
    }
}

async fn rebuild_board(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    match state.storage.rebuild_board(&board.board_id) {
        Ok(mat) => Json(json!({
            "ok": true,
            "messages": mat.messages.len(),
            "channels": mat.channels.len(),
            "rejected": mat.rejected_event_ids.len(),
        }))
        .into_response(),
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "rebuild_failed",
            e.to_string(),
        ),
    }
}

async fn board_snapshot(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let bid = &board.board_id;
    let messages = state.storage.get_messages(bid).unwrap_or_default();
    let channels = state.storage.get_channels(bid).unwrap_or_default();
    let actors = state.storage.get_actors(bid).unwrap_or_default();
    let grants = state.storage.get_grants(bid).unwrap_or_default();
    let schemas = state.storage.get_schemas(bid).unwrap_or_default();
    let schedules_vec = state.storage.get_schedules(bid).unwrap_or_default();
    let mut schedules: BTreeMap<String, Value> = BTreeMap::new();
    for s in schedules_vec {
        if let Some(id) = s.get("id").and_then(|v| v.as_str()) {
            schedules.insert(id.to_string(), s);
        }
    }
    let attachments = state.storage.list_attachments(bid).unwrap_or_default();
    let sync_threads = state.storage.get_all_sync_threads(bid).unwrap_or_default();
    let sync_copies = state.storage.get_sync_copies(bid).unwrap_or_default();
    let members = state.storage.get_members(bid).unwrap_or_default();
    let max_local_seq = state.storage.max_local_seq(bid).unwrap_or(0);
    let heads = state.storage.current_heads(bid).unwrap_or_default();
    let batches: Vec<Value> = state
        .storage
        .with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT principal, batch_id, request_digest, task_ids_json FROM mat_batches WHERE board_id = ?1",
            )?;
            let rows = stmt
                .query_map(params![bid], |r| {
                    Ok(json!({
                        "principal": r.get::<_, String>(0)?,
                        "batch_id": r.get::<_, String>(1)?,
                        "request_digest": r.get::<_, String>(2)?,
                        "task_ids": serde_json::from_str::<Value>(&r.get::<_, String>(3)?).unwrap_or(json!([])),
                    }))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .unwrap_or_default();

    Json(json!({
        "board": board,
        "max_local_seq": max_local_seq,
        "heads": heads,
        "messages": messages,
        "channels": channels,
        "actors": actors,
        "grants": grants,
        "schemas": schemas,
        "schedules": schedules,
        "attachments": attachments,
        "sync_threads": sync_threads,
        "sync_copies": sync_copies,
        "members": members,
        "batches": batches,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct CommitEventItem {
    #[serde(rename = "type")]
    event_type: String,
    payload: Value,
    profile: Option<String>,
    delegation: Option<DelegationGrant>,
}

#[derive(Deserialize)]
struct CommitPrecondition {
    /// Expected revision on a message (`409 revision_conflict` if mismatched)
    revision: Option<(String, i64)>,
    /// Expected newest message in a thread (`409 newer_message` if a reply came after)
    reply_after: Option<(String, String)>,
    /// Expected label values on a message (`409 label_conflict` if mismatched)
    labels_if: Option<(String, BTreeMap<String, Option<String>>)>,
    /// Expected task epoch/state for atomic single-node claim/settle races
    task_claim_ready: Option<String>,
    /// Require channel does not exist (`409 channel_exists`)
    channel_absent: Option<String>,
}

#[derive(Deserialize)]
struct CommitReq {
    events: Vec<CommitEventItem>,
    precondition: Option<CommitPrecondition>,
}

async fn commit_events(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
    Json(req): Json<CommitReq>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let bid = board.board_id.clone();

    // Acquire per-board mutex BEFORE checking preconditions so concurrent local HTTP races are strictly atomic!
    let lock = state.board_lock(&bid).await;
    let _guard = lock.lock().await;

    if let Some(pre) = &req.precondition {
        if let Some((msg_id, expected_rev)) = &pre.revision {
            match state.storage.get_message(&bid, msg_id) {
                Ok(Some(m)) if m.revision == *expected_rev => {}
                Ok(Some(_)) => {
                    return err_resp(
                        StatusCode::CONFLICT,
                        "revision_conflict",
                        "message has changed since it was read",
                    );
                }
                _ => {
                    return err_resp(
                        StatusCode::NOT_FOUND,
                        "message_not_found",
                        format!("message not found: #{msg_id}"),
                    );
                }
            }
        }
        if let Some((root_id, after_id)) = &pre.reply_after {
            let all_msgs = state.storage.get_messages(&bid).unwrap_or_default();
            let thread_msgs: Vec<_> = all_msgs
                .into_iter()
                .filter(|m| m.msg_id == *root_id || m.re.as_deref() == Some(root_id.as_str()))
                .collect();
            let newest = thread_msgs.last().map(|m| m.msg_id.as_str());
            if newest != Some(after_id.as_str()) {
                return err_resp(
                    StatusCode::CONFLICT,
                    "newer_message",
                    "a newer message was posted in this thread",
                );
            }
        }
        if let Some((msg_id, expected)) = &pre.labels_if {
            match state.storage.get_message(&bid, msg_id) {
                Ok(Some(m)) => {
                    for (k, exp_val) in expected {
                        let actual = m.labels.get(k).map(String::as_str);
                        if actual != exp_val.as_deref() {
                            return err_resp(
                                StatusCode::CONFLICT,
                                "label_conflict",
                                format!("label {k} did not match precondition"),
                            );
                        }
                    }
                }
                _ => {
                    return err_resp(
                        StatusCode::NOT_FOUND,
                        "message_not_found",
                        format!("message not found: #{msg_id}"),
                    );
                }
            }
        }
        if let Some(task_id) = &pre.task_claim_ready {
            match state.storage.get_message(&bid, task_id) {
                Ok(Some(m)) => {
                    let Some(task) = &m.task else {
                        return err_resp(StatusCode::NOT_FOUND, "not_a_task", "not a task");
                    };
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    let lapsed = task.state == "claimed"
                        && task
                            .claim
                            .as_ref()
                            .and_then(|c| chrono::DateTime::parse_from_rfc3339(&c.until).ok())
                            .map(|dt| dt.timestamp_millis() <= now_ms)
                            .unwrap_or(false);
                    if task.state == "claimed" && !lapsed {
                        return err_resp(
                            StatusCode::CONFLICT,
                            "task_claimed",
                            format!("#{task_id} is already claimed"),
                        );
                    }
                    if task.state != "ready" && !lapsed {
                        return err_resp(
                            StatusCode::CONFLICT,
                            match task.state.as_str() {
                                "waiting" => "task_waiting",
                                "blocked" => "task_blocked",
                                _ => "task_finished",
                            },
                            format!("#{task_id} is {}", task.state),
                        );
                    }
                }
                _ => {
                    return err_resp(
                        StatusCode::NOT_FOUND,
                        "message_not_found",
                        format!("message not found: #{task_id}"),
                    );
                }
            }
        }
        if let Some(ch_path) = &pre.channel_absent {
            let channels = state.storage.get_channels(&bid).unwrap_or_default();
            if channels.iter().any(|c| c.path == *ch_path) {
                return err_resp(
                    StatusCode::CONFLICT,
                    "channel_exists",
                    format!("channel already exists: {ch_path}"),
                );
            }
        }
    }

    // Now sign, encrypt, persist, and broadcast under the SAME board lock!
    let board_key = if board.private {
        match state.storage.current_board_key(&bid) {
            Ok(k) => k,
            Err(e) => {
                return err_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "key_error",
                    e.to_string(),
                );
            }
        }
    } else {
        None
    };
    let kp = state.identity_keypair().await;
    let principal_pk = state.principal_pubkey().await;
    let default_del = state.default_delegation().await;

    let mut committed = Vec::with_capacity(req.events.len());
    let mut envelopes = Vec::with_capacity(req.events.len());
    let mut parents = match state.storage.current_heads(&bid) {
        Ok(h) => h,
        Err(e) => {
            return err_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                e.to_string(),
            );
        }
    };
    let base_seq = match state
        .storage
        .next_author_sequence(&bid, &kp.public_key_hex())
    {
        Ok(s) => s,
        Err(e) => {
            return err_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                e.to_string(),
            );
        }
    };

    for (offset, item) in req.events.into_iter().enumerate() {
        let seq = base_seq + offset as u64;
        let hlc = state.clock.tick();
        let ts = hlc.wall_ms;
        let ev = match atlify_board_protocol::SignedEvent::create_and_sign(
            &kp,
            principal_pk.clone(),
            item.profile,
            item.delegation.or_else(|| default_del.clone()),
            bid.clone(),
            parents,
            seq,
            hlc,
            ts,
            item.event_type,
            item.payload,
        ) {
            Ok(e) => e,
            Err(e) => return err_resp(StatusCode::BAD_REQUEST, "sign_failed", e.to_string()),
        };
        let env = match WireEnvelope::seal(&ev, board_key.as_ref()) {
            Ok(w) => w,
            Err(e) => {
                return err_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "seal_failed",
                    e.to_string(),
                );
            }
        };
        parents = vec![ev.id.clone()];
        committed.push(json!({
            "event_id": ev.id,
            "msg_id": ev.message_id(),
            "type": ev.body.event_type,
            "timestamp": ev.body.timestamp,
        }));
        envelopes.push(env);
    }

    let max_seq = match state.storage.ingest_envelopes_batch(&envelopes, Some(&kp)) {
        Ok(s) => s.max(state.storage.max_local_seq(&bid).unwrap_or(0)),
        Err(e) => return err_resp(StatusCode::BAD_REQUEST, "ingest_failed", e.to_string()),
    };

    drop(_guard);
    let _ = state.board_events_tx.send(bid.clone());

    // Async best-effort gossip broadcast
    let net = state.network.clone();
    let bid_clone = bid.clone();
    tokio::spawn(async move {
        for env in envelopes {
            let _ = net
                .broadcast_gossip(
                    &bid_clone,
                    &atlify_board_network::GossipPayload::EventEnvelope {
                        board_id: bid_clone.clone(),
                        envelope: env,
                    },
                )
                .await;
        }
    });

    Json(json!({
        "committed": committed,
        "max_local_seq": max_seq,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct IngestRawReq {
    envelope_b64: String,
}

async fn ingest_raw_envelope(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
    Json(req): Json<IngestRawReq>,
) -> Response {
    let _ = state.resolve_board(&board_ref).await;
    use base64::Engine;
    let raw = match base64::engine::general_purpose::STANDARD.decode(&req.envelope_b64) {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::BAD_REQUEST, "bad_base64", e.to_string()),
    };
    let env = match WireEnvelope::from_cbor_bytes(&raw) {
        Ok(e) => e,
        Err(e) => return err_resp(StatusCode::BAD_REQUEST, "bad_envelope", e.to_string()),
    };
    let kp = state.identity_keypair().await;
    match state.storage.ingest_envelope(&env, Some(&kp)) {
        Ok(IngestOutcome::Applied {
            applied_ids,
            max_local_seq,
        }) => {
            let _ = state.board_events_tx.send(env.board_id().to_string());
            Json(json!({ "outcome": "applied", "applied_ids": applied_ids, "max_local_seq": max_local_seq }))
                .into_response()
        }
        Ok(IngestOutcome::Duplicate) => Json(json!({ "outcome": "duplicate" })).into_response(),
        Ok(IngestOutcome::Quarantined {
            event_id,
            missing_parents,
        }) => Json(json!({ "outcome": "quarantined", "event_id": event_id, "missing_parents": missing_parents }))
            .into_response(),
        Ok(IngestOutcome::StoredBlind {
            event_id,
            local_seq,
        }) => Json(json!({ "outcome": "stored_blind", "event_id": event_id, "local_seq": local_seq }))
            .into_response(),
        Err(e) => err_resp(StatusCode::FORBIDDEN, "rejected_event", e.to_string()),
    }
}

#[derive(Deserialize)]
struct WaitEventsQuery {
    after_seq: Option<i64>,
    last: Option<usize>,
    wait_ms: Option<u64>,
    limit: Option<usize>,
}

async fn wait_board_events(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
    Query(q): Query<WaitEventsQuery>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let bid = board.board_id;
    let limit = q.limit.unwrap_or(500).min(10_000);

    if let Some(last) = q.last {
        let events = state
            .storage
            .get_feed_events_last(&bid, last)
            .unwrap_or_default();
        let max_seq = state.storage.max_local_seq(&bid).unwrap_or(0);
        return Json(json!({ "events": events, "max_local_seq": max_seq })).into_response();
    }

    let after = q
        .after_seq
        .unwrap_or_else(|| state.storage.max_local_seq(&bid).unwrap_or(0));
    let wait_ms = q.wait_ms.unwrap_or(0).min(300_000);

    let events = state
        .storage
        .get_feed_events_after(&bid, after, limit)
        .unwrap_or_default();
    if !events.is_empty() || wait_ms == 0 {
        let max_seq = state.storage.max_local_seq(&bid).unwrap_or(after);
        return Json(json!({ "events": events, "max_local_seq": max_seq })).into_response();
    }

    let mut rx = state.board_events_tx.subscribe();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
    loop {
        let evs = state
            .storage
            .get_feed_events_after(&bid, after, limit)
            .unwrap_or_default();
        if !evs.is_empty() {
            let max_seq = state.storage.max_local_seq(&bid).unwrap_or(after);
            return Json(json!({ "events": evs, "max_local_seq": max_seq })).into_response();
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            let max_seq = state.storage.max_local_seq(&bid).unwrap_or(after);
            return Json(json!({ "events": [], "max_local_seq": max_seq })).into_response();
        }
        let _ = tokio::time::timeout(deadline - now, rx.recv()).await;
    }
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
}

async fn search_board(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
    Query(query): Query<SearchQuery>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    match state.storage.search_messages_fts(&board.board_id, &query.q) {
        Ok(msg_ids) => Json(json!({ "msg_ids": msg_ids })).into_response(),
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "search_failed",
            e.to_string(),
        ),
    }
}

async fn upload_blob(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let name = headers
        .get("x-board-filename")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("file")
        .to_string();
    let mime = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();
    let uploaded_by = headers
        .get("x-atlify-board-uploader")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    match state
        .upload_blob(&board.board_id, body.to_vec(), name, mime, uploaded_by)
        .await
    {
        Ok(att) => Json(json!({ "attachment": att })).into_response(),
        Err(e) => err_resp(StatusCode::BAD_REQUEST, "upload_failed", e.to_string()),
    }
}

async fn download_blob(
    State(state): State<Arc<DaemonState>>,
    Path((board_ref, att_id)): Path<(String, String)>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    match state.download_blob(&board.board_id, &att_id).await {
        Ok(Some((att, data))) => (
            StatusCode::OK,
            [
                ("content-type", att.mime_type),
                ("x-board-filename", att.name),
                ("x-atlify-board-blake3", att.blake3_hash),
            ],
            data,
        )
            .into_response(),
        Ok(None) => err_resp(
            StatusCode::NOT_FOUND,
            "attachment_not_found",
            format!("no attachment: {att_id}"),
        ),
        Err(e) => err_resp(StatusCode::NOT_FOUND, "attachment_not_found", e.to_string()),
    }
}

#[derive(Deserialize)]
struct PostTypingReq {
    thread: String,
    channel: String,
    actor: Value,
    status: Option<String>,
    lease_s: Option<i64>,
}

async fn post_typing(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
    Json(req): Json<PostTypingReq>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let now = chrono::Utc::now().timestamp_millis();
    let lease_ms = req.lease_s.unwrap_or(120).clamp(1, 120) * 1000;
    state
        .set_typing(
            TypingEntry {
                board_id: board.board_id,
                thread: req.thread,
                channel: req.channel,
                actor: req.actor,
                status: req.status,
                started_at_ms: now,
                expires_at_ms: now + lease_ms,
            },
            true,
        )
        .await;
    Json(json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct DeleteTypingReq {
    thread: String,
    actor_id: String,
}

async fn delete_typing(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
    Json(req): Json<DeleteTypingReq>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    state
        .clear_typing(&board.board_id, &req.thread, &req.actor_id)
        .await;
    Json(json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct ListTypingQuery {
    after: Option<String>,
    wait_ms: Option<u64>,
}

async fn list_typing(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
    Query(q): Query<ListTypingQuery>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let bid = board.board_id;
    let wait_ms = q.wait_ms.unwrap_or(0).min(300_000);
    let compute_cursor = |entries: &[TypingEntry]| -> String {
        let mut h = blake3::Hasher::new();
        for e in entries {
            h.update(e.thread.as_bytes());
            h.update(b"|");
            h.update(
                e.actor
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .as_bytes(),
            );
            h.update(b"|");
            h.update(e.status.as_deref().unwrap_or("").as_bytes());
            h.update(b"\n");
        }
        format!("typ_{}", &h.finalize().to_hex()[..24])
    };

    let entries = state.list_typing(&bid).await;
    let cursor = compute_cursor(&entries);
    if q.after.as_deref() != Some(cursor.as_str()) || wait_ms == 0 {
        return Json(json!({ "typing": entries, "cursor": cursor })).into_response();
    }

    let mut rx = state.typing_tx.subscribe();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
    loop {
        let cur = state.list_typing(&bid).await;
        let cur_cursor = compute_cursor(&cur);
        if q.after.as_deref() != Some(cur_cursor.as_str()) {
            return Json(json!({ "typing": cur, "cursor": cur_cursor })).into_response();
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Json(json!({ "typing": cur, "cursor": cur_cursor })).into_response();
        }
        let _ = tokio::time::timeout(deadline - now, rx.recv()).await;
    }
}

#[derive(Deserialize)]
struct QuorumReq {
    command: QuorumCommand,
}

async fn quorum_exec(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
    Json(req): Json<QuorumReq>,
) -> Response {
    if state.task_mode != TaskConsistencyMode::Strict {
        return err_resp(
            StatusCode::BAD_REQUEST,
            "not_strict_mode",
            "node is running in optimistic task mode",
        );
    }
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let Some(ep) = state.network.endpoint() else {
        return err_resp(
            StatusCode::SERVICE_UNAVAILABLE,
            "quorum_unavailable",
            "strict mode quorum requires networking to be enabled",
        );
    };
    let peers = state.quorum_peers.read().await.clone();
    let now_ms = chrono::Utc::now().timestamp_millis();
    match run_quorum_command(
        ep,
        &state.storage,
        &board.board_id,
        &peers,
        req.command,
        now_ms,
    )
    .await
    {
        Ok(res) => Json(json!({ "ok": true, "result": res })).into_response(),
        Err(QuorumError::QuorumUnavailable {
            needed,
            total,
            reached,
        }) => err_resp(
            StatusCode::SERVICE_UNAVAILABLE,
            "quorum_unavailable",
            format!(
                "strict task quorum unavailable: need {needed} of {total} peers, reached {reached}"
            ),
        ),
        Err(QuorumError::TaskClaimed { until }) => err_resp(
            StatusCode::CONFLICT,
            "task_claimed",
            format!("task is claimed until {until}"),
        ),
        Err(QuorumError::ClaimLost { expected }) => err_resp(
            StatusCode::CONFLICT,
            "claim_lost",
            format!("claim at epoch {expected} is over or fenced"),
        ),
        Err(e) => err_resp(
            StatusCode::SERVICE_UNAVAILABLE,
            "quorum_error",
            e.to_string(),
        ),
    }
}

// =========================================================================
// Durable watchers & matches
// =========================================================================

async fn list_watchers(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    match state.storage.list_watchers(&board.board_id) {
        Ok(watchers) => Json(json!({ "watchers": watchers })).into_response(),
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            e.to_string(),
        ),
    }
}

#[derive(Deserialize)]
struct UpsertWatcherReq {
    owner: String,
    watch: Value,
    sync: Value,
    hash: String,
    url: Option<String>,
    path: Option<String>,
    branch: Option<String>,
    checkpoint_seq: Option<i64>,
}

async fn upsert_watcher(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
    Json(req): Json<UpsertWatcherReq>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let rec = LocalWatcherRecord {
        board_id: board.board_id.clone(),
        owner: req.owner.clone(),
        watch: req.watch,
        sync: req.sync,
        hash: req.hash,
        url: req.url,
        path: req.path,
        branch: req.branch,
        last_checkpoint_seq: req
            .checkpoint_seq
            .unwrap_or_else(|| state.storage.max_local_seq(&board.board_id).unwrap_or(0)),
    };
    if let Err(e) = state.storage.upsert_watcher(&rec) {
        return err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            e.to_string(),
        );
    }
    if let Some(cp) = req.checkpoint_seq {
        let _ = state
            .storage
            .update_watcher_checkpoint(&board.board_id, &req.owner, cp);
    }
    Json(json!({ "watcher": rec })).into_response()
}

#[derive(Deserialize)]
struct EnqueueMatchReq {
    owner: String,
    watcher: String,
    thread_key: String,
    event_id: String,
    event_json: Value,
    created_seq: i64,
    checkpoint_seq: Option<i64>,
}

async fn enqueue_match(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
    Json(req): Json<EnqueueMatchReq>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let match_id = format!(
        "m_{}",
        &blake3::hash(
            format!(
                "{}|{}|{}|{}",
                board.board_id, req.owner, req.watcher, req.event_id
            )
            .as_bytes()
        )
        .to_hex()[..24]
    );
    let rec = WatcherMatchRecord {
        match_id: match_id.clone(),
        board_id: board.board_id.clone(),
        owner: req.owner.clone(),
        watcher: req.watcher,
        thread_key: req.thread_key,
        event_id: req.event_id,
        event_json: req.event_json,
        lease_id: None,
        lease_until_ms: 0,
        attempt: 0,
        next_retry_ms: 0,
        acked: false,
        failed_reason: None,
        created_seq: req.created_seq,
    };
    match state.storage.enqueue_watcher_match(&rec) {
        Ok(inserted) => {
            if let Some(cp) = req.checkpoint_seq {
                let _ = state
                    .storage
                    .update_watcher_checkpoint(&board.board_id, &req.owner, cp);
            }
            Json(json!({ "match_id": match_id, "inserted": inserted })).into_response()
        }
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            e.to_string(),
        ),
    }
}

#[derive(Deserialize)]
struct LeaseMatchesQuery {
    owner: String,
    limit: Option<usize>,
    lease_ms: Option<i64>,
}

async fn lease_matches(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
    Query(q): Query<LeaseMatchesQuery>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    match state.storage.lease_watcher_matches(
        &board.board_id,
        &q.owner,
        q.limit.unwrap_or(10),
        now_ms,
        q.lease_ms.unwrap_or(300_000),
    ) {
        Ok(matches) => Json(json!({ "matches": matches })).into_response(),
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            e.to_string(),
        ),
    }
}

#[derive(Deserialize)]
struct AckMatchReq {
    owner: String,
    lease: String,
    error: Option<String>,
    skip: Option<bool>,
}

async fn ack_match(
    State(state): State<Arc<DaemonState>>,
    Path((board_ref, match_id)): Path<(String, String)>,
    Json(req): Json<AckMatchReq>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    match state.storage.ack_watcher_match(
        &board.board_id,
        &req.owner,
        &match_id,
        &req.lease,
        req.error.as_deref(),
        req.skip.unwrap_or(false),
        now_ms,
    ) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(atlify_board_storage::StorageError::NotFound(code)) => {
            err_resp(StatusCode::NOT_FOUND, &code, "match not found")
        }
        Err(atlify_board_storage::StorageError::Conflict(code)) => {
            err_resp(StatusCode::CONFLICT, &code, "stale lease")
        }
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            e.to_string(),
        ),
    }
}

// =========================================================================
// Durable sync inbox (platform events)
// =========================================================================

#[derive(Deserialize)]
struct SyncInboxPushReq {
    owner: String,
    events: Vec<SyncInboxItemIn>,
}

#[derive(Deserialize)]
struct SyncInboxItemIn {
    id: String,
    event: Value,
    raw: Value,
}

async fn push_sync_inbox(
    State(state): State<Arc<DaemonState>>,
    Path((board_ref, key)): Path<(String, String)>,
    Json(req): Json<SyncInboxPushReq>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let now_iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let res = state.storage.with_conn(|conn| {
        let tx = conn.transaction()?;
        for item in req.events {
            let thread = item
                .event
                .get("thread")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let channel = item
                .event
                .get("channel")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let next_seq: i64 = tx.query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM local_sync_inbox WHERE board_id = ?1",
                params![&board.board_id],
                |r| r.get(0),
            )?;
            tx.execute(
                r#"
                INSERT OR IGNORE INTO local_sync_inbox
                (board_id, owner, sync_key, event_id, thread, channel, event_json, raw_json, created_at, seq)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                "#,
                params![
                    &board.board_id,
                    &req.owner,
                    &key,
                    &item.id,
                    &thread,
                    &channel,
                    serde_json::to_string(&item.event).unwrap(),
                    serde_json::to_string(&item.raw).unwrap(),
                    &now_iso,
                    next_seq,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    });
    match res {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            e.to_string(),
        ),
    }
}

#[derive(Deserialize)]
struct SyncInboxQuery {
    owner: Option<String>,
    channel: Option<String>,
    limit: Option<usize>,
}

async fn next_sync_inbox(
    State(state): State<Arc<DaemonState>>,
    Path((board_ref, key)): Path<(String, String)>,
    Query(q): Query<SyncInboxQuery>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let owner = q.owner.unwrap_or_default();
    let limit = q.limit.unwrap_or(10);
    let now_ms = chrono::Utc::now().timestamp_millis();
    let res = state.storage.with_conn(|conn| {
        let tx = conn.transaction()?;
        let mut busy_threads = std::collections::HashSet::new();
        {
            let mut stmt = tx.prepare(
                "SELECT DISTINCT thread FROM local_sync_inbox WHERE board_id = ?1 AND owner = ?2 AND sync_key = ?3 AND acked = 0 AND lease_until_ms > ?4",
            )?;
            for r in stmt.query_map(params![&board.board_id, &owner, &key, now_ms], |r| {
                r.get::<_, String>(0)
            })? {
                busy_threads.insert(r?);
            }
        }
        let rows: Vec<(String, String, String, String, i64)> = {
            let mut stmt = tx.prepare(
                r#"
                SELECT event_id, thread, event_json, raw_json, attempt
                FROM local_sync_inbox
                WHERE board_id = ?1 AND owner = ?2 AND sync_key = ?3 AND acked = 0 AND lease_until_ms <= ?4 AND next_retry_ms <= ?4
                ORDER BY seq ASC
                "#,
            )?;
            let mapped = stmt.query_map(params![&board.board_id, &owner, &key, now_ms], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };
        let mut items = Vec::new();
        for (event_id, thread, ev_s, raw_s, attempt) in rows {
            if items.len() >= limit {
                break;
            }
            if busy_threads.contains(&thread) {
                continue;
            }
            busy_threads.insert(thread.clone());
            let lease = format!("sl_{}", uuid::Uuid::new_v4().simple());
            let next_attempt = attempt + 1;
            tx.execute(
                "UPDATE local_sync_inbox SET lease_id = ?1, lease_until_ms = ?2, attempt = ?3 WHERE board_id = ?4 AND owner = ?5 AND sync_key = ?6 AND event_id = ?7",
                params![&lease, now_ms + 300_000, next_attempt, &board.board_id, &owner, &key, &event_id],
            )?;
            items.push(json!({
                "id": event_id,
                "key": key,
                "thread": thread,
                "lease": lease,
                "attempt": next_attempt,
                "event": serde_json::from_str::<Value>(&ev_s).unwrap_or(Value::Null),
                "raw": serde_json::from_str::<Value>(&raw_s).unwrap_or(Value::Null),
            }));
        }
        tx.commit()?;
        Ok(items)
    });
    match res {
        Ok(items) => Json(json!({ "items": items })).into_response(),
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            e.to_string(),
        ),
    }
}

#[derive(Deserialize)]
struct SyncInboxAckReq {
    owner: String,
    lease: String,
    error: Option<String>,
}

async fn ack_sync_inbox(
    State(state): State<Arc<DaemonState>>,
    Path((board_ref, key, event_id)): Path<(String, String, String)>,
    Json(req): Json<SyncInboxAckReq>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    let res = state.storage.with_conn(|conn| {
        let row: Option<(Option<String>, i64, i64)> = conn
            .query_row(
                "SELECT lease_id, lease_until_ms, attempt FROM local_sync_inbox WHERE board_id = ?1 AND owner = ?2 AND sync_key = ?3 AND event_id = ?4",
                params![&board.board_id, &req.owner, &key, &event_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((cur_lease, lease_until, attempt)) = row else {
            return Err(atlify_board_storage::StorageError::NotFound("no_event".into()));
        };
        if cur_lease.as_deref() != Some(req.lease.as_str()) || lease_until < now_ms {
            return Err(atlify_board_storage::StorageError::Conflict("stale_lease".into()));
        }
        if req.error.is_none() || attempt >= 5 {
            conn.execute(
                "UPDATE local_sync_inbox SET acked = 1, lease_until_ms = 0 WHERE board_id = ?1 AND owner = ?2 AND sync_key = ?3 AND event_id = ?4",
                params![&board.board_id, &req.owner, &key, &event_id],
            )?;
        } else {
            let backoff = 500 * (1i64 << (attempt - 1).min(6));
            conn.execute(
                "UPDATE local_sync_inbox SET lease_id = NULL, lease_until_ms = 0, next_retry_ms = ?1 WHERE board_id = ?2 AND owner = ?3 AND sync_key = ?4 AND event_id = ?5",
                params![now_ms + backoff, &board.board_id, &req.owner, &key, &event_id],
            )?;
        }
        Ok(())
    });
    match res {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(atlify_board_storage::StorageError::NotFound(_)) => err_resp(
            StatusCode::NOT_FOUND,
            "not_found",
            "sync inbox item not found",
        ),
        Err(atlify_board_storage::StorageError::Conflict(_)) => {
            err_resp(StatusCode::CONFLICT, "stale_lease", "stale lease")
        }
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            e.to_string(),
        ),
    }
}

async fn list_sync_inbox(
    State(state): State<Arc<DaemonState>>,
    Path((board_ref, key)): Path<(String, String)>,
    Query(q): Query<SyncInboxQuery>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let limit = q.limit.unwrap_or(50) as i64;
    let res = state.storage.with_conn(|conn| {
        let mut stmt = conn.prepare(
            r#"
            SELECT event_id, channel, created_at, sync_key, event_json, raw_json, owner
            FROM local_sync_inbox
            WHERE board_id = ?1 AND sync_key = ?2
            ORDER BY seq DESC
            LIMIT ?3
            "#,
        )?;
        let rows = stmt
            .query_map(params![&board.board_id, &key, limit], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let out: Vec<Value> = rows
            .into_iter()
            .filter(|(_, ch, _, _, _, _, own)| {
                q.channel.as_deref().map(|c| c == ch).unwrap_or(true)
                    && q.owner.as_deref().map(|o| o == own).unwrap_or(true)
            })
            .map(|(id, channel, created_at, sync, ev_s, raw_s, _)| {
                json!({
                    "id": id,
                    "channel": channel,
                    "createdAt": created_at,
                    "sync": sync,
                    "event": serde_json::from_str::<Value>(&ev_s).unwrap_or(Value::Null),
                    "raw": serde_json::from_str::<Value>(&raw_s).unwrap_or(Value::Null),
                })
            })
            .collect();
        Ok(out)
    });
    match res {
        Ok(events) => Json(json!({ "events": events })).into_response(),
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            e.to_string(),
        ),
    }
}

// =========================================================================
// Durable personal inbox state (per-board persisted JSON in SQLite local_meta)
// =========================================================================

async fn get_inbox_state(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let key = format!("inbox_state:{}", board.board_id);
    let val = state
        .storage
        .get_meta(&key)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or(Value::Null);
    Json(json!({ "state": val })).into_response()
}

#[derive(Deserialize)]
struct PutInboxStateReq {
    state: Value,
}

async fn put_inbox_state(
    State(state): State<Arc<DaemonState>>,
    Path(board_ref): Path<String>,
    Json(req): Json<PutInboxStateReq>,
) -> Response {
    let board = match state.resolve_board(&board_ref).await {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::NOT_FOUND, "board_not_found", e.to_string()),
    };
    let key = format!("inbox_state:{}", board.board_id);
    match state
        .storage
        .set_meta(&key, &serde_json::to_string(&req.state).unwrap())
    {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            e.to_string(),
        ),
    }
}
