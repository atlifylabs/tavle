use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path as AxumPath, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
    routing::{delete, get, patch, post},
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_stream::wrappers::BroadcastStream;
use tracing::info;

use atlify_board_identity::{DelegationKind, PeerBootstrap};

use crate::engine::BoardEngine;
use crate::error::{CoreError, CoreResult};
use crate::types::{NodeServerMeta, PostInput, ReplyInput, TaskCreateInput};

#[derive(Clone)]
pub struct HttpState {
    pub engine: Arc<BoardEngine>,
    pub auth_token: String,
}

async fn auth_middleware(State(state): State<HttpState>, req: Request, next: Next) -> Response {
    let header_tok = req
        .headers()
        .get("x-atlify-board-token")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            req.headers()
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("Bearer "))
        });
    if header_tok != Some(state.auth_token.as_str()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "code": "unauthorized", "message": "invalid or missing bearer token" } })),
        )
            .into_response();
    }
    next.run(req).await
}

pub fn build_router(engine: Arc<BoardEngine>, auth_token: String) -> Router {
    let state = HttpState { engine, auth_token };
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/whoami", get(whoami))
        .route("/api/v1/doctor", get(doctor))
        .route("/api/v1/shutdown", post(shutdown))
        // Identity management
        .route("/api/v1/identity/delegate", post(identity_delegate))
        .route("/api/v1/identity/backup", post(identity_backup))
        .route("/api/v1/identity/rotate", post(identity_rotate))
        // Boards & P2P
        .route("/api/v1/boards", get(list_boards).post(create_board))
        .route("/api/v1/dms", get(list_dms))
        .route("/api/v1/dms/peer", post(open_peer_dm))
        .route("/api/v1/dms/agent", post(open_agent_dm))
        .route("/api/v1/stream", get(node_stream))
        .route("/api/v1/join", post(join_board))
        .route("/api/v1/import", post(import_board))
        .route("/api/v1/boards/{board}/snapshot", get(board_snapshot))
        .route("/api/v1/boards/{board}/stream", get(board_stream))
        .route("/api/v1/boards/{board}/invite", post(create_invite))
        .route(
            "/api/v1/boards/{board}/peers",
            get(list_peers).post(add_peer),
        )
        .route("/api/v1/boards/{board}/sync", post(sync_board))
        .route("/api/v1/boards/{board}/revoke", post(revoke_member))
        .route("/api/v1/boards/{board}/export", get(export_board))
        // Channels
        .route(
            "/api/v1/boards/{board}/channels",
            get(list_channels).post(create_channel),
        )
        .route(
            "/api/v1/boards/{board}/channels/rename",
            post(rename_channel),
        )
        // Feed, Threads, Messages, Search, Events, Typing
        .route("/api/v1/boards/{board}/activity", get(activity_feed))
        .route("/api/v1/boards/{board}/threads", get(list_threads))
        .route("/api/v1/boards/{board}/threads/{id}", get(get_thread))
        .route("/api/v1/boards/{board}/search", get(search_messages))
        .route("/api/v1/boards/{board}/events", get(poll_events))
        .route("/api/v1/boards/{board}/messages", post(post_message))
        .route(
            "/api/v1/boards/{board}/messages/{id}",
            patch(edit_message).delete(delete_message),
        )
        .route(
            "/api/v1/boards/{board}/messages/{id}/reply",
            post(reply_message),
        )
        .route(
            "/api/v1/boards/{board}/messages/{id}/react",
            post(react_message),
        )
        .route(
            "/api/v1/boards/{board}/messages/{id}/labels",
            post(label_message),
        )
        .route(
            "/api/v1/boards/{board}/typing",
            get(list_typing).post(set_typing),
        )
        // Attachments
        .route(
            "/api/v1/boards/{board}/attachments",
            post(upload_attachment),
        )
        .route(
            "/api/v1/boards/{board}/attachments/{id}",
            get(download_attachment),
        )
        // Tasks
        .route(
            "/api/v1/boards/{board}/tasks",
            get(list_tasks).post(create_task),
        )
        .route(
            "/api/v1/boards/{board}/tasks/{id}/assign",
            post(assign_task),
        )
        .route("/api/v1/boards/{board}/tasks/{id}/claim", post(claim_task))
        .route("/api/v1/boards/{board}/tasks/{id}/renew", post(renew_task))
        .route(
            "/api/v1/boards/{board}/tasks/{id}/release",
            post(release_task),
        )
        .route(
            "/api/v1/boards/{board}/tasks/{id}/complete",
            post(complete_task),
        )
        .route("/api/v1/boards/{board}/tasks/{id}/fail", post(fail_task))
        .route("/api/v1/boards/{board}/tasks/{id}/block", post(block_task))
        .route(
            "/api/v1/boards/{board}/tasks/{id}/unblock",
            post(unblock_task),
        )
        .route(
            "/api/v1/boards/{board}/tasks/{id}/reopen",
            post(reopen_task),
        )
        .route(
            "/api/v1/boards/{board}/tasks/{id}/cancel",
            post(cancel_task),
        )
        // Grants & Per-Agent RBAC Policies
        .route(
            "/api/v1/boards/{board}/grants",
            get(list_grants).post(create_grant),
        )
        .route("/api/v1/boards/{board}/grants/{id}", delete(revoke_grant))
        .route(
            "/api/v1/boards/{board}/agents",
            get(list_agents).post(set_agent_policy),
        )
        .route(
            "/api/v1/boards/{board}/agents/remove",
            post(remove_agent_policy),
        )
        // Inbox
        .route("/api/v1/boards/{board}/inbox", get(list_inbox))
        .route("/api/v1/boards/{board}/inbox/follow", post(inbox_follow))
        .route(
            "/api/v1/boards/{board}/inbox/unfollow",
            post(inbox_unfollow),
        )
        .route("/api/v1/boards/{board}/inbox/mark", post(inbox_mark))
        // Schedules
        .route(
            "/api/v1/boards/{board}/schedules",
            get(list_schedules).post(create_schedule),
        )
        .route(
            "/api/v1/boards/{board}/schedules/{id}",
            delete(cancel_schedule),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state)
}

pub struct RunningHttpServer {
    pub meta: NodeServerMeta,
    pub meta_path: PathBuf,
    pub handle: tokio::task::JoinHandle<()>,
}

/// Start an authenticated local HTTP/SSE API server (and optional Unix socket) for `engine`,
/// writing `<storage>/node.json` with mode 0600 for automatic CLI/UI discovery.
pub async fn serve_node(
    engine: Arc<BoardEngine>,
    bind_addr: &str,
    default_board_ref: &str,
    auth_token: Option<String>,
) -> CoreResult<RunningHttpServer> {
    let token = auth_token.unwrap_or_else(|| {
        let mut buf = [0u8; 24];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut buf);
        hex::encode(buf)
    });
    let board = engine.resolve_board(default_board_ref).await?;
    let router = build_router(engine.clone(), token.clone());

    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|e| CoreError::Internal(format!("bind {bind_addr}: {e}")))?;
    let local_addr: SocketAddr = listener
        .local_addr()
        .map_err(|e| CoreError::Internal(e.to_string()))?;
    let http_url = format!("http://{local_addr}");

    let me = engine.whoami().await;
    let meta = NodeServerMeta {
        version: env!("CARGO_PKG_VERSION").into(),
        protocol_version: 1,
        pid: std::process::id(),
        storage: engine.storage_dir.display().to_string(),
        http_url: http_url.clone(),
        socket: None,
        auth_token: token,
        board_id: board.board_id,
        board_name: board.name,
        handle: me.handle,
        pubkey: me.pubkey,
        principal: me.principal,
        endpoint_id: me.endpoint_id,
        bootstrap: me.bootstrap,
    };

    let meta_path = engine.storage_dir.join("node.json");
    write_meta_secure(&meta_path, &meta)?;

    let mut shutdown_rx = engine.shutdown_tx.subscribe();
    let cleanup_path = meta_path.clone();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.recv().await;
            })
            .await;
        let _ = std::fs::remove_file(&cleanup_path);
    });

    info!(url = %http_url, "atlify-board pure-Rust HTTP/SSE server listening");
    Ok(RunningHttpServer {
        meta,
        meta_path,
        handle,
    })
}

fn write_meta_secure(path: &Path, meta: &NodeServerMeta) -> CoreResult<()> {
    let bytes = serde_json::to_vec_pretty(meta).map_err(|e| CoreError::Internal(e.to_string()))?;
    std::fs::write(path, bytes).map_err(|e| CoreError::Internal(e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Route handlers
// -----------------------------------------------------------------------------

async fn health(State(st): State<HttpState>) -> Json<Value> {
    let me = st.engine.whoami().await;
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "protocol_version": 1,
        "handle": me.handle,
        "principal": me.principal,
        "pubkey": me.pubkey,
        "endpoint_id": me.endpoint_id,
        "bootstrap": me.bootstrap,
        "task_mode": me.task_mode,
        "replica": me.replica,
        "blind": me.blind,
    }))
}

async fn whoami(State(st): State<HttpState>) -> Json<Value> {
    Json(json!(st.engine.whoami().await))
}

async fn doctor(State(st): State<HttpState>) -> CoreResult<Json<Value>> {
    Ok(Json(json!(st.engine.doctor().await?)))
}

async fn shutdown(State(st): State<HttpState>) -> Json<Value> {
    let eng = st.engine.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        eng.shutdown().await;
    });
    Json(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct DelegateReq {
    profile: String,
    kind: Option<String>,
    board_id: Option<String>,
    can: Option<BTreeMap<String, Vec<String>>>,
    expires_in_s: Option<u64>,
}

async fn identity_delegate(
    State(st): State<HttpState>,
    Json(req): Json<DelegateReq>,
) -> CoreResult<Json<Value>> {
    let kind = match req.kind.as_deref() {
        Some("device") => DelegationKind::Device,
        _ => DelegationKind::Agent,
    };
    let can = req.can.unwrap_or_else(|| {
        BTreeMap::from([(
            "*".into(),
            vec!["read".into(), "post".into(), "react".into(), "label".into()],
        )])
    });
    let (delegation, token, secret_key) = st
        .engine
        .issue_delegation(req.profile, kind, can, req.board_id, req.expires_in_s)
        .await?;
    Ok(Json(json!({
        "delegation": delegation,
        "token": token,
        "delegate_secret_key": secret_key,
    })))
}

#[derive(Deserialize)]
struct BackupReq {
    passphrase: String,
}

async fn identity_backup(
    State(st): State<HttpState>,
    Json(req): Json<BackupReq>,
) -> CoreResult<Json<Value>> {
    let bundle = st.engine.export_identity_backup(&req.passphrase).await?;
    Ok(Json(json!({ "bundle": bundle })))
}

async fn identity_rotate(State(st): State<HttpState>) -> CoreResult<Json<Value>> {
    let proof = st.engine.rotate_identity().await?;
    Ok(Json(json!({ "proof": proof })))
}

async fn list_boards(State(st): State<HttpState>) -> CoreResult<Json<Value>> {
    Ok(Json(json!({ "boards": st.engine.list_boards()? })))
}

#[derive(Deserialize)]
struct CreateBoardReq {
    name: String,
    #[serde(default = "default_true")]
    private: bool,
    revocation_policy: Option<String>,
}

fn default_true() -> bool {
    true
}

async fn create_board(
    State(st): State<HttpState>,
    Json(req): Json<CreateBoardReq>,
) -> CoreResult<Json<Value>> {
    let board = st
        .engine
        .ensure_board(&req.name, req.private, req.revocation_policy.as_deref())
        .await?;
    Ok(Json(json!({ "board": board })))
}

async fn list_dms(State(st): State<HttpState>) -> CoreResult<Json<Value>> {
    let dms = st.engine.list_direct_messages(&[]).await?;
    Ok(Json(json!({ "dms": dms })))
}

#[derive(Deserialize)]
struct OpenPeerDmReq {
    pubkey: String,
    handle: Option<String>,
}

async fn open_peer_dm(
    State(st): State<HttpState>,
    Json(req): Json<OpenPeerDmReq>,
) -> CoreResult<Json<Value>> {
    let board = st
        .engine
        .open_peer_dm(&req.pubkey, req.handle.as_deref())
        .await?;
    Ok(Json(json!({ "board": board })))
}

#[derive(Deserialize)]
struct OpenAgentDmReq {
    profile: String,
}

async fn open_agent_dm(
    State(st): State<HttpState>,
    Json(req): Json<OpenAgentDmReq>,
) -> CoreResult<Json<Value>> {
    let board = st.engine.open_agent_dm(&req.profile).await?;
    Ok(Json(json!({ "board": board })))
}

async fn board_snapshot(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
) -> CoreResult<Json<Value>> {
    let snap = st.engine.board_snapshot(&board).await?;
    Ok(Json(json!(snap)))
}

async fn node_stream(
    State(st): State<HttpState>,
) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
    let rx = st.engine.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|item| async move {
        let Ok(upd) = item else { return None };
        let data = serde_json::to_string(&upd).unwrap_or_else(|_| "{}".into());
        Some(Ok(SseEvent::default().event("update").data(data)))
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

async fn board_stream(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
) -> CoreResult<Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>>> {
    let b = st.engine.resolve_board(&board).await?;
    let bid = b.board_id;
    let rx = st.engine.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(move |item| {
        let target = bid.clone();
        async move {
            let Ok(upd) = item else { return None };
            if upd.board_id != target {
                return None;
            }
            let data = serde_json::to_string(&upd).unwrap_or_else(|_| "{}".into());
            Some(Ok(SseEvent::default().event("update").data(data)))
        }
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

#[derive(Deserialize)]
struct InviteReq {
    can: Option<BTreeMap<String, Vec<String>>>,
    expires_in_s: Option<u64>,
    invitee_pubkey: Option<String>,
}

async fn create_invite(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Json(req): Json<InviteReq>,
) -> CoreResult<Json<Value>> {
    let (details, ticket) = st
        .engine
        .create_invite(&board, req.can, req.expires_in_s, req.invitee_pubkey)
        .await?;
    Ok(Json(json!({ "ticket": ticket, "details": details })))
}

#[derive(Deserialize)]
struct JoinReq {
    ticket: String,
    #[serde(default)]
    blind: bool,
}

async fn join_board(
    State(st): State<HttpState>,
    Json(req): Json<JoinReq>,
) -> CoreResult<Json<Value>> {
    let (board, sync) = st.engine.join_by_ticket(&req.ticket, req.blind).await?;
    Ok(Json(json!({ "board": board, "sync": sync })))
}

async fn list_peers(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
) -> CoreResult<Json<Value>> {
    let peers = st.engine.list_peers(Some(&board)).await?;
    Ok(Json(json!({ "peers": peers })))
}

#[derive(Deserialize)]
struct AddPeerReq {
    endpoint_id: String,
    relay_url: Option<String>,
    #[serde(default)]
    direct_addrs: Vec<String>,
    #[serde(default)]
    quorum: bool,
}

async fn add_peer(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Json(req): Json<AddPeerReq>,
) -> CoreResult<Json<Value>> {
    let ep = st
        .engine
        .add_peer(
            &board,
            PeerBootstrap {
                endpoint_id: req.endpoint_id,
                relay_url: req.relay_url,
                direct_addrs: req.direct_addrs,
            },
            req.quorum,
        )
        .await?;
    Ok(Json(json!({ "ok": true, "endpoint_id": ep })))
}

async fn sync_board(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
) -> CoreResult<Json<Value>> {
    let b = st.engine.resolve_board(&board).await?;
    let results = st.engine.sync_board(&b.board_id).await?;
    let stats = st.engine.storage.board_sync_stats(&b.board_id)?;
    Ok(Json(json!({ "results": results, "stats": stats })))
}

#[derive(Deserialize)]
struct RevokeReq {
    pubkey: String,
}

async fn revoke_member(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Json(req): Json<RevokeReq>,
) -> CoreResult<Json<Value>> {
    let epoch = st.engine.revoke_member(&board, &req.pubkey).await?;
    Ok(Json(json!({ "ok": true, "new_epoch": epoch })))
}

async fn export_board(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
) -> CoreResult<Json<Value>> {
    Ok(Json(st.engine.export_archive(&board).await?))
}

async fn import_board(
    State(st): State<HttpState>,
    Json(bundle): Json<Value>,
) -> CoreResult<Json<Value>> {
    let (board_id, applied) = st.engine.import_archive(&bundle).await?;
    Ok(Json(json!({ "board_id": board_id, "applied": applied })))
}

async fn list_channels(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
) -> CoreResult<Json<Value>> {
    Ok(Json(
        json!({ "channels": st.engine.list_channels(&board).await? }),
    ))
}

#[derive(Deserialize)]
struct CreateChannelReq {
    channel: String,
    profile: Option<String>,
}

async fn create_channel(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Json(req): Json<CreateChannelReq>,
) -> CoreResult<Json<Value>> {
    let ch = st
        .engine
        .create_channel(&board, &req.channel, req.profile.as_deref())
        .await?;
    Ok(Json(json!({ "channel": ch })))
}

#[derive(Deserialize)]
struct RenameChannelReq {
    from: String,
    to: String,
    profile: Option<String>,
}

async fn rename_channel(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Json(req): Json<RenameChannelReq>,
) -> CoreResult<Json<Value>> {
    st.engine
        .rename_channel(&board, &req.from, &req.to, req.profile.as_deref())
        .await?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct ListQuery {
    channel: Option<String>,
    text: Option<String>,
    label: Option<String>,
    state: Option<String>,
    limit: Option<usize>,
    after: Option<i64>,
}

fn parse_label_param(raw: Option<&str>) -> Option<(&str, Option<&str>)> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((k, v)) = s.split_once('=') {
        Some((k, Some(v)))
    } else {
        Some((s, None))
    }
}

async fn activity_feed(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Query(q): Query<ListQuery>,
) -> CoreResult<Json<Value>> {
    let msgs = st
        .engine
        .activity_feed(&board, q.text.as_deref(), q.limit.unwrap_or(100))
        .await?;
    Ok(Json(json!({ "messages": msgs })))
}

async fn list_threads(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Query(q): Query<ListQuery>,
) -> CoreResult<Json<Value>> {
    let threads = st
        .engine
        .list_threads(
            &board,
            q.channel.as_deref(),
            q.text.as_deref(),
            parse_label_param(q.label.as_deref()),
            q.limit.unwrap_or(50),
        )
        .await?;
    Ok(Json(json!({ "threads": threads })))
}

async fn get_thread(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
) -> CoreResult<Json<Value>> {
    Ok(Json(json!(st.engine.get_thread(&board, &id).await?)))
}

async fn search_messages(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Query(q): Query<ListQuery>,
) -> CoreResult<Json<Value>> {
    let query = q.text.as_deref().unwrap_or("");
    let msgs = st
        .engine
        .search_messages(&board, query, q.channel.as_deref(), q.limit.unwrap_or(50))
        .await?;
    Ok(Json(json!({ "messages": msgs })))
}

async fn poll_events(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Query(q): Query<ListQuery>,
) -> CoreResult<Json<Value>> {
    let (events, max_seq) = st
        .engine
        .poll_events(&board, q.after.unwrap_or(0), q.limit.unwrap_or(100))
        .await?;
    Ok(Json(json!({ "events": events, "cursor": max_seq })))
}

async fn post_message(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Json(input): Json<PostInput>,
) -> CoreResult<(StatusCode, Json<Value>)> {
    let msg = st.engine.post(&board, input).await?;
    Ok((StatusCode::CREATED, Json(json!({ "message": msg }))))
}

async fn reply_message(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
    Json(mut input): Json<ReplyInput>,
) -> CoreResult<(StatusCode, Json<Value>)> {
    if input.re.is_empty() {
        input.re = id;
    }
    let msg = st.engine.reply(&board, input).await?;
    Ok((StatusCode::CREATED, Json(json!({ "message": msg }))))
}

#[derive(Deserialize)]
struct EditReq {
    text: String,
    profile: Option<String>,
}

async fn edit_message(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
    Json(req): Json<EditReq>,
) -> CoreResult<Json<Value>> {
    let msg = st
        .engine
        .edit_message(&board, &id, req.text, req.profile.as_deref())
        .await?;
    Ok(Json(json!({ "message": msg })))
}

#[derive(Deserialize)]
struct ProfileQuery {
    profile: Option<String>,
}

async fn delete_message(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
    Query(q): Query<ProfileQuery>,
) -> CoreResult<Json<Value>> {
    st.engine
        .delete_message(&board, &id, q.profile.as_deref())
        .await?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct ReactReq {
    emoji: String,
    profile: Option<String>,
}

async fn react_message(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
    Json(req): Json<ReactReq>,
) -> CoreResult<Json<Value>> {
    let msg = st
        .engine
        .toggle_reaction(&board, &id, &req.emoji, req.profile.as_deref())
        .await?;
    Ok(Json(json!({ "message": msg })))
}

#[derive(Deserialize)]
struct LabelReq {
    #[serde(default)]
    set: BTreeMap<String, String>,
    #[serde(default)]
    unset: Vec<String>,
    profile: Option<String>,
}

async fn label_message(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
    Json(req): Json<LabelReq>,
) -> CoreResult<Json<Value>> {
    let msg = st
        .engine
        .set_labels(&board, &id, req.set, req.unset, req.profile.as_deref())
        .await?;
    Ok(Json(json!({ "message": msg })))
}

async fn list_typing(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
) -> CoreResult<Json<Value>> {
    Ok(Json(
        json!({ "typing": st.engine.list_typing(&board).await? }),
    ))
}

#[derive(Deserialize)]
struct TypingReq {
    thread: String,
    status: Option<String>,
    profile: Option<String>,
}

async fn set_typing(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Json(req): Json<TypingReq>,
) -> CoreResult<Json<Value>> {
    let entry = st
        .engine
        .set_typing(&board, &req.thread, req.status, req.profile.as_deref())
        .await?;
    Ok(Json(json!({ "typing": entry })))
}

async fn upload_attachment(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> CoreResult<(StatusCode, Json<Value>)> {
    let name = headers
        .get("x-file-name")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("attachment.bin")
        .to_string();
    let mime = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();
    let profile = headers
        .get("x-atlify-board-profile")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let att = st
        .engine
        .upload_attachment(&board, body.to_vec(), name, mime, profile.as_deref())
        .await?;
    Ok((StatusCode::CREATED, Json(json!({ "attachment": att }))))
}

async fn download_attachment(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
) -> CoreResult<Response> {
    let (att, data) = st.engine.download_attachment(&board, &id).await?;
    Ok((
        [
            (header::CONTENT_TYPE, att.mime_type),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}\"", att.name),
            ),
        ],
        data,
    )
        .into_response())
}

async fn list_tasks(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Query(q): Query<ListQuery>,
) -> CoreResult<Json<Value>> {
    let tasks = st
        .engine
        .list_tasks(
            &board,
            q.channel.as_deref(),
            q.state.as_deref(),
            parse_label_param(q.label.as_deref()),
        )
        .await?;
    Ok(Json(json!({ "tasks": tasks })))
}

async fn create_task(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Json(input): Json<TaskCreateInput>,
) -> CoreResult<(StatusCode, Json<Value>)> {
    let task = st.engine.create_task(&board, input).await?;
    Ok((StatusCode::CREATED, Json(json!({ "task": task }))))
}

#[derive(Deserialize)]
struct ClaimReq {
    lease_s: Option<u64>,
    profile: Option<String>,
}

async fn claim_task(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
    Json(req): Json<ClaimReq>,
) -> CoreResult<Json<Value>> {
    let res = st
        .engine
        .claim_task(&board, &id, req.lease_s, req.profile.as_deref())
        .await?;
    Ok(Json(json!(res)))
}

async fn renew_task(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
    Json(req): Json<ClaimReq>,
) -> CoreResult<Json<Value>> {
    let task = st
        .engine
        .renew_task(&board, &id, req.lease_s, req.profile.as_deref())
        .await?;
    Ok(Json(json!({ "task": task })))
}

#[derive(Deserialize)]
struct ProfileReq {
    profile: Option<String>,
}

async fn release_task(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
    Json(req): Json<ProfileReq>,
) -> CoreResult<Json<Value>> {
    let task = st
        .engine
        .release_task(&board, &id, req.profile.as_deref())
        .await?;
    Ok(Json(json!({ "task": task })))
}

#[derive(Deserialize)]
struct CompleteReq {
    result: Option<String>,
    profile: Option<String>,
}

async fn complete_task(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
    Json(req): Json<CompleteReq>,
) -> CoreResult<Json<Value>> {
    let task = st
        .engine
        .complete_task(&board, &id, req.result, req.profile.as_deref())
        .await?;
    Ok(Json(json!({ "task": task })))
}

#[derive(Deserialize)]
struct ReasonReq {
    reason: String,
    profile: Option<String>,
}

async fn fail_task(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
    Json(req): Json<ReasonReq>,
) -> CoreResult<Json<Value>> {
    let task = st
        .engine
        .fail_task(&board, &id, req.reason, req.profile.as_deref())
        .await?;
    Ok(Json(json!({ "task": task })))
}

async fn block_task(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
    Json(req): Json<ReasonReq>,
) -> CoreResult<Json<Value>> {
    let task = st
        .engine
        .block_task(&board, &id, req.reason, req.profile.as_deref())
        .await?;
    Ok(Json(json!({ "task": task })))
}

async fn unblock_task(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
    Json(req): Json<ProfileReq>,
) -> CoreResult<Json<Value>> {
    let task = st
        .engine
        .unblock_task(&board, &id, req.profile.as_deref())
        .await?;
    Ok(Json(json!({ "task": task })))
}

#[derive(Deserialize)]
struct AssignTaskReq {
    #[serde(rename = "for")]
    assigned_for: Option<String>,
    profile: Option<String>,
}

async fn assign_task(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
    Json(req): Json<AssignTaskReq>,
) -> CoreResult<Json<Value>> {
    let task = st
        .engine
        .assign_task(&board, &id, req.assigned_for, req.profile.as_deref())
        .await?;
    Ok(Json(json!({ "task": task })))
}

async fn reopen_task(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
    Json(req): Json<ProfileReq>,
) -> CoreResult<Json<Value>> {
    let task = st
        .engine
        .reopen_task(&board, &id, req.profile.as_deref())
        .await?;
    Ok(Json(json!({ "task": task })))
}

async fn cancel_task(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
    Json(req): Json<ReasonReq>,
) -> CoreResult<Json<Value>> {
    let task = st
        .engine
        .cancel_task(&board, &id, req.reason, req.profile.as_deref())
        .await?;
    Ok(Json(json!({ "task": task })))
}

async fn list_grants(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
) -> CoreResult<Json<Value>> {
    Ok(Json(
        json!({ "grants": st.engine.list_grants(&board).await? }),
    ))
}

#[derive(Deserialize)]
struct CreateGrantReq {
    principals: Vec<Value>,
    can: BTreeMap<String, Value>,
    profile: Option<String>,
}

async fn create_grant(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Json(req): Json<CreateGrantReq>,
) -> CoreResult<Json<Value>> {
    let grant = st
        .engine
        .create_grant(&board, req.principals, req.can, req.profile.as_deref())
        .await?;
    Ok(Json(json!({ "grant": grant })))
}

async fn revoke_grant(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
    Query(q): Query<ProfileQuery>,
) -> CoreResult<Json<Value>> {
    st.engine
        .revoke_grant(&board, &id, q.profile.as_deref())
        .await?;
    Ok(Json(json!({ "ok": true })))
}

async fn list_agents(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
) -> CoreResult<Json<Value>> {
    let policies = st.engine.list_agent_policies(&board).await?;
    Ok(Json(json!({ "agents": policies })))
}

#[derive(Deserialize)]
struct SetAgentPolicyReq {
    profile: String,
    role: Option<String>,
    can: Option<BTreeMap<String, Vec<String>>>,
    #[serde(default)]
    paused: bool,
    expires_in_s: Option<u64>,
}

async fn set_agent_policy(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Json(req): Json<SetAgentPolicyReq>,
) -> CoreResult<Json<Value>> {
    let policy = st
        .engine
        .set_agent_policy(
            &board,
            &req.profile,
            req.role.as_deref(),
            req.can,
            req.paused,
            req.expires_in_s,
        )
        .await?;
    Ok(Json(json!({ "agent": policy })))
}

#[derive(Deserialize)]
struct RemoveAgentPolicyReq {
    profile: String,
}

async fn remove_agent_policy(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Json(req): Json<RemoveAgentPolicyReq>,
) -> CoreResult<Json<Value>> {
    st.engine.remove_agent_policy(&board, &req.profile).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn list_inbox(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
) -> CoreResult<Json<Value>> {
    let b = st.engine.resolve_board(&board).await?;
    let items = st.engine.compute_inbox(&b.board_id).await?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
struct TargetReq {
    target: String,
}

async fn inbox_follow(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Json(req): Json<TargetReq>,
) -> CoreResult<Json<Value>> {
    let state = st.engine.follow(&board, &req.target).await?;
    Ok(Json(json!({ "state": state })))
}

async fn inbox_unfollow(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Json(req): Json<TargetReq>,
) -> CoreResult<Json<Value>> {
    let state = st.engine.unfollow(&board, &req.target).await?;
    Ok(Json(json!({ "state": state })))
}

#[derive(Deserialize)]
struct MarkReq {
    thread_id: String,
    read: bool,
}

async fn inbox_mark(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Json(req): Json<MarkReq>,
) -> CoreResult<Json<Value>> {
    let state = st
        .engine
        .mark_inbox(&board, &req.thread_id, req.read)
        .await?;
    Ok(Json(json!({ "state": state })))
}

async fn list_schedules(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
) -> CoreResult<Json<Value>> {
    let b = st.engine.resolve_board(&board).await?;
    let schedules = st.engine.storage.get_schedules(&b.board_id)?;
    Ok(Json(json!({ "schedules": schedules })))
}

#[derive(Deserialize)]
struct ScheduleReq {
    channel: String,
    text: String,
    delay_s: u64,
    profile: Option<String>,
}

async fn create_schedule(
    State(st): State<HttpState>,
    AxumPath(board): AxumPath<String>,
    Json(req): Json<ScheduleReq>,
) -> CoreResult<Json<Value>> {
    let sched = st
        .engine
        .create_schedule(
            &board,
            &req.channel,
            req.text,
            req.delay_s,
            req.profile.as_deref(),
        )
        .await?;
    Ok(Json(json!({ "schedule": sched })))
}

async fn cancel_schedule(
    State(st): State<HttpState>,
    AxumPath((board, id)): AxumPath<(String, String)>,
) -> CoreResult<Json<Value>> {
    st.engine.cancel_schedule(&board, &id).await?;
    Ok(Json(json!({ "ok": true })))
}
