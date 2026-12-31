//! Mobile FFI surface for atlify-board powered by BoltFFI.
//!
//! Exposes a clean, typed, async-ready mobile API over `atlify-board-core`'s pure-Rust
//! local-first SQLite + E2EE Iroh P2P engine so native iOS (SwiftUI) and Android
//! (Jetpack Compose) clients share one engine and one wire protocol.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use atlify_board_core::{
    BoardEngine, BoardSnapshot, CoreError, NodeConfig, PostInput, ReplyInput, TaskCreateInput,
    classify_role_from_can, describe_agent_capabilities, display_actor, effective_task_state,
    is_actor_revoked, is_dm_board_id, revoked_member_pubkeys,
};
use atlify_board_storage::fold::{FoldedActor, FoldedAttachment, FoldedFeedEvent, FoldedMessage};
use boltffi::{data, error, export};

boltffi::scaffolding!();

/// Error returned across the BoltFFI boundary (maps to Swift `throws` / Kotlin exceptions).
#[error]
#[derive(Debug, Clone)]
pub enum MobileError {
    InvalidInput { message: String },
    NotFound { message: String },
    Forbidden { message: String },
    Conflict { message: String },
    Network { message: String },
    Internal { message: String },
}

impl std::fmt::Display for MobileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInput { message }
            | Self::NotFound { message }
            | Self::Forbidden { message }
            | Self::Conflict { message }
            | Self::Network { message }
            | Self::Internal { message } => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for MobileError {}

impl From<CoreError> for MobileError {
    fn from(err: CoreError) -> Self {
        let message = err.to_string();
        match err {
            CoreError::BadRequest(_) => Self::InvalidInput { message },
            CoreError::NotFound(_) => Self::NotFound { message },
            CoreError::Forbidden(_) => Self::Forbidden { message },
            CoreError::Conflict(_) => Self::Conflict { message },
            CoreError::Network(_) => Self::Network { message },
            _ => Self::Internal { message },
        }
    }
}

#[data]
#[derive(Debug, Clone)]
pub struct MobileIdentity {
    pub pubkey: String,
    pub principal: String,
    pub handle: String,
    pub endpoint_id: Option<String>,
}

#[data]
#[derive(Debug, Clone)]
pub struct MobileBoardSummary {
    pub board_id: String,
    pub name: String,
    pub is_private: bool,
    pub epoch: u32,
    pub peer_count: u32,
    pub open_task_count: u32,
    pub unread_inbox_count: u32,
}

#[data]
#[derive(Debug, Clone)]
pub struct MobileChannel {
    pub path: String,
    pub chat_message_count: u32,
    pub thread_count: u32,
    pub open_task_count: u32,
    pub last_seq: i64,
}

#[data]
#[derive(Debug, Clone)]
pub struct MobileReaction {
    pub emoji: String,
    pub count: u32,
    pub reacted_by_me: bool,
}

#[data]
#[derive(Debug, Clone)]
pub struct MobileAttachment {
    pub id: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub blake3_hash: String,
}

#[data]
#[derive(Debug, Clone)]
pub struct MobileTaskInfo {
    pub state: String,
    pub assigned_for: Option<String>,
    pub claimed_by: Option<String>,
    pub claim_until: Option<String>,
    pub needs: Vec<String>,
    pub result: Option<String>,
    pub reason: Option<String>,
    pub blocked_reason: Option<String>,
}

#[data]
#[derive(Debug, Clone)]
pub struct MobileMessage {
    pub msg_id: String,
    pub channel: String,
    pub text: String,
    pub re: Option<String>,
    pub by_actor: String,
    pub by_display: String,
    pub created_at: String,
    pub edited_at: Option<String>,
    pub reply_count: u32,
    pub reactions: Vec<MobileReaction>,
    pub attachments: Vec<MobileAttachment>,
    pub task: Option<MobileTaskInfo>,
    pub local_seq: i64,
}

#[data]
#[derive(Debug, Clone)]
pub struct MobileThreadDetail {
    pub root: MobileMessage,
    pub replies: Vec<MobileMessage>,
}

#[data]
#[derive(Debug, Clone)]
pub struct MobileMember {
    pub pubkey: String,
    pub handle: String,
    pub is_creator: bool,
    pub is_me: bool,
    pub revoked: bool,
}

#[data]
#[derive(Debug, Clone)]
pub struct MobileAgent {
    pub profile: String,
    pub via: String,
    pub is_local: bool,
    pub role: String,
    pub summary: String,
}

#[data]
#[derive(Debug, Clone)]
pub struct MobileDmSummary {
    pub board_id: String,
    pub kind: String,
    pub target_id: String,
    pub label: String,
    pub subtitle: String,
    pub message_count: u32,
    pub last_text: Option<String>,
    pub last_at: Option<String>,
}

#[data]
#[derive(Debug, Clone)]
pub struct MobileInboxItem {
    pub thread_id: String,
    pub channel: String,
    pub reason: String,
    pub latest_by: String,
    pub latest_text: String,
    pub latest_at: String,
    pub unread: bool,
    pub is_task: bool,
}

#[data]
#[derive(Debug, Clone)]
pub struct MobileBoardSnapshot {
    pub board: MobileBoardSummary,
    pub me: MobileIdentity,
    pub boards: Vec<MobileBoardSummary>,
    pub channels: Vec<MobileChannel>,
    /// Chat root messages only (tasks excluded so channel chats and tasks stay cleanly separated).
    pub chat_threads: Vec<MobileMessage>,
    /// Task root items only (with effective lease-aware state).
    pub tasks: Vec<MobileMessage>,
    pub members: Vec<MobileMember>,
    /// Active agents only (agents hosted by revoked members are excluded).
    pub agents: Vec<MobileAgent>,
    pub direct_messages: Vec<MobileDmSummary>,
    pub inbox: Vec<MobileInboxItem>,
    pub connected_peers: u32,
    pub max_local_seq: i64,
}

#[data]
#[derive(Debug, Clone)]
pub struct MobileFeedEvent {
    pub board_id: String,
    pub event_id: String,
    pub event_type: String,
    pub channel: Option<String>,
    pub msg_id: Option<String>,
    pub thread_id: Option<String>,
    pub by_display: String,
    pub text_preview: String,
    pub created_at: String,
    pub local_seq: i64,
}

#[data]
#[derive(Debug, Clone, Copy)]
pub struct MobileSyncOutcome {
    pub peers_synced: u32,
    pub events_pulled: u32,
    pub events_pushed: u32,
}

static MOBILE_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

fn mobile_runtime() -> Result<&'static tokio::runtime::Runtime, MobileError> {
    if let Some(rt) = MOBILE_RUNTIME.get() {
        return Ok(rt);
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(8 * 1024 * 1024)
        .build()
        .map_err(|e| MobileError::Internal {
            message: format!("failed to build tokio runtime: {e}"),
        })?;
    let _ = MOBILE_RUNTIME.set(rt);
    MOBILE_RUNTIME.get().ok_or_else(|| MobileError::Internal {
        message: "mobile runtime initialization failed".into(),
    })
}

/// Stateful atlify-board mobile node handle shared across SwiftUI (iOS) and Jetpack Compose (Android).
#[export]
pub struct AtlifyBoardMobileNode {
    engine: Arc<BoardEngine>,
}

#[export]
impl AtlifyBoardMobileNode {
    /// Open or initialize an atlify-board node in `storage_dir` (e.g. iOS Application Support or Android filesDir).
    ///
    /// Pass `enable_network = true` for live Iroh P2P QUIC + relay sync across cellular/Wi-Fi, or
    /// `false` for offline/unit-test usage.
    pub async fn open(
        storage_dir: String,
        handle: Option<String>,
        enable_network: bool,
    ) -> Result<Self, MobileError> {
        Self::open_internal(storage_dir, handle, enable_network, false).await
    }

    /// Open a local-LAN-only P2P node (mDNS/direct without public relay; useful for local testing).
    pub async fn open_lan(
        storage_dir: String,
        handle: Option<String>,
    ) -> Result<Self, MobileError> {
        Self::open_internal(storage_dir, handle, true, true).await
    }

    /// Return the local device's cryptographic identity and Iroh endpoint ID.
    pub async fn whoami(&self) -> MobileIdentity {
        let engine = self.engine.clone();
        let Ok(rt) = mobile_runtime() else {
            return MobileIdentity {
                pubkey: String::new(),
                principal: String::new(),
                handle: String::new(),
                endpoint_id: None,
            };
        };
        rt.spawn(async move {
            let w = engine.whoami().await;
            MobileIdentity {
                pubkey: w.pubkey,
                principal: w.principal,
                handle: w.handle,
                endpoint_id: w.endpoint_id,
            }
        })
        .await
        .unwrap_or(MobileIdentity {
            pubkey: String::new(),
            principal: String::new(),
            handle: String::new(),
            endpoint_id: None,
        })
    }

    /// List all non-DM workspace boards stored on this device.
    pub async fn list_boards(&self) -> Result<Vec<MobileBoardSummary>, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let boards = engine.list_boards()?;
            let mut out = Vec::new();
            for b in boards {
                if is_dm_board_id(&b.board_id) {
                    continue;
                }
                let snap = engine.board_snapshot(&b.board_id).await?;
                out.push(summarize_board(&snap));
            }
            Ok(out)
        })
        .await
    }

    /// Create a new local workspace board.
    pub async fn create_board(
        &self,
        name: String,
        is_private: bool,
    ) -> Result<MobileBoardSummary, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let b = engine.ensure_board(&name, is_private, None).await?;
            let snap = engine.board_snapshot(&b.board_id).await?;
            Ok(summarize_board(&snap))
        })
        .await
    }

    /// Join an existing atlify-board workspace from an `ab1_...` invite ticket and run initial P2P sync.
    pub async fn join_invite(&self, ticket: String) -> Result<MobileBoardSummary, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let (board, _sync) = engine.join_by_ticket(&ticket, false).await?;
            let snap = engine.board_snapshot(&board.board_id).await?;
            Ok(summarize_board(&snap))
        })
        .await
    }

    /// Mint an `ab1_...` invite ticket for `board_id` (optionally expiring after `expires_in_s` seconds).
    pub async fn create_invite(
        &self,
        board_id: String,
        expires_in_s: Option<u64>,
    ) -> Result<String, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let (_ticket, encoded) = engine
                .create_invite(&board_id, None, expires_in_s, None)
                .await?;
            Ok(encoded)
        })
        .await
    }

    /// Trigger an immediate P2P sync session with all known peers on `board_id`.
    pub async fn sync_board(&self, board_id: String) -> Result<MobileSyncOutcome, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let results = engine.sync_board(&board_id).await?;
            let events_pulled: usize = results.iter().map(|r| r.received).sum();
            let events_pushed: usize = results.iter().map(|r| r.sent).sum();
            Ok(MobileSyncOutcome {
                peers_synced: results.len() as u32,
                events_pulled: events_pulled as u32,
                events_pushed: events_pushed as u32,
            })
        })
        .await
    }

    /// Load a full reactive snapshot for `board_id` (chat threads and tasks cleanly separated).
    pub async fn snapshot(&self, board_id: String) -> Result<MobileBoardSnapshot, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let snap = engine.board_snapshot(&board_id).await?;
            let all_boards = engine.list_boards()?;
            let mut board_summaries = Vec::new();
            for b in all_boards {
                if is_dm_board_id(&b.board_id) {
                    continue;
                }
                if b.board_id == snap.board.board_id {
                    board_summaries.push(summarize_board(&snap));
                } else if let Ok(other_snap) = engine.board_snapshot(&b.board_id).await {
                    board_summaries.push(summarize_board(&other_snap));
                }
            }
            Ok(convert_snapshot(&snap, board_summaries))
        })
        .await
    }

    /// Load a single chat thread or task together with all its replies.
    pub async fn get_thread(
        &self,
        board_id: String,
        root_msg_id: String,
    ) -> Result<MobileThreadDetail, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let snap = engine.board_snapshot(&board_id).await?;
            let detail = engine.get_thread(&board_id, &root_msg_id).await?;
            let att_map = attachment_index(&snap.attachments);
            let now_ms = chrono::Utc::now().timestamp_millis();
            let root = convert_message(
                &detail.message,
                detail.replies.len() as u32,
                &snap.actors,
                &snap.me.principal,
                &att_map,
                now_ms,
            );
            let replies = detail
                .replies
                .iter()
                .map(|r| convert_message(r, 0, &snap.actors, &snap.me.principal, &att_map, now_ms))
                .collect();
            Ok(MobileThreadDetail { root, replies })
        })
        .await
    }

    /// Create a channel on `board_id`.
    pub async fn create_channel(
        &self,
        board_id: String,
        channel: String,
    ) -> Result<MobileChannel, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let ch = engine.create_channel(&board_id, &channel, None).await?;
            Ok(MobileChannel {
                path: ch.path,
                chat_message_count: 0,
                thread_count: 0,
                open_task_count: 0,
                last_seq: ch.last_seq,
            })
        })
        .await
    }

    /// Post a new chat message to `channel` on `board_id`.
    pub async fn post_message(
        &self,
        board_id: String,
        channel: String,
        text: String,
    ) -> Result<MobileMessage, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let msg = engine
                .post(
                    &board_id,
                    PostInput {
                        channel,
                        text,
                        labels: BTreeMap::new(),
                        attachments: vec![],
                        profile: None,
                        client_id: None,
                    },
                )
                .await?;
            let snap = engine.board_snapshot(&board_id).await?;
            let att_map = attachment_index(&snap.attachments);
            Ok(convert_message(
                &msg,
                0,
                &snap.actors,
                &snap.me.principal,
                &att_map,
                chrono::Utc::now().timestamp_millis(),
            ))
        })
        .await
    }

    /// Reply inside an existing chat thread or task thread.
    pub async fn reply_message(
        &self,
        board_id: String,
        root_msg_id: String,
        text: String,
    ) -> Result<MobileMessage, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let msg = engine
                .reply(
                    &board_id,
                    ReplyInput {
                        re: root_msg_id,
                        text,
                        labels: BTreeMap::new(),
                        attachments: vec![],
                        profile: None,
                    },
                )
                .await?;
            let snap = engine.board_snapshot(&board_id).await?;
            let att_map = attachment_index(&snap.attachments);
            Ok(convert_message(
                &msg,
                0,
                &snap.actors,
                &snap.me.principal,
                &att_map,
                chrono::Utc::now().timestamp_millis(),
            ))
        })
        .await
    }

    /// Toggle an emoji reaction on `msg_id`.
    pub async fn toggle_reaction(
        &self,
        board_id: String,
        msg_id: String,
        emoji: String,
    ) -> Result<MobileMessage, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let msg = engine
                .toggle_reaction(&board_id, &msg_id, &emoji, None)
                .await?;
            let snap = engine.board_snapshot(&board_id).await?;
            let att_map = attachment_index(&snap.attachments);
            Ok(convert_message(
                &msg,
                0,
                &snap.actors,
                &snap.me.principal,
                &att_map,
                chrono::Utc::now().timestamp_millis(),
            ))
        })
        .await
    }

    /// Edit one of your own messages.
    pub async fn edit_message(
        &self,
        board_id: String,
        msg_id: String,
        text: String,
    ) -> Result<MobileMessage, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let msg = engine.edit_message(&board_id, &msg_id, text, None).await?;
            let snap = engine.board_snapshot(&board_id).await?;
            let att_map = attachment_index(&snap.attachments);
            Ok(convert_message(
                &msg,
                0,
                &snap.actors,
                &snap.me.principal,
                &att_map,
                chrono::Utc::now().timestamp_millis(),
            ))
        })
        .await
    }

    /// Soft-delete one of your own messages.
    pub async fn delete_message(
        &self,
        board_id: String,
        msg_id: String,
    ) -> Result<(), MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            engine.delete_message(&board_id, &msg_id, None).await?;
            Ok(())
        })
        .await
    }

    /// Create a new task on `board_id` under `channel`, optionally assigned to `assigned_for`.
    pub async fn create_task(
        &self,
        board_id: String,
        channel: String,
        text: String,
        assigned_for: Option<String>,
    ) -> Result<MobileMessage, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let msg = engine
                .create_task(
                    &board_id,
                    TaskCreateInput {
                        channel,
                        text,
                        labels: BTreeMap::new(),
                        attachments: vec![],
                        needs: vec![],
                        assigned_for,
                        profile: None,
                        claim: false,
                        lease_s: None,
                    },
                )
                .await?;
            let snap = engine.board_snapshot(&board_id).await?;
            let att_map = attachment_index(&snap.attachments);
            Ok(convert_message(
                &msg,
                0,
                &snap.actors,
                &snap.me.principal,
                &att_map,
                chrono::Utc::now().timestamp_millis(),
            ))
        })
        .await
    }

    /// Claim a ready task with an optional lease duration in seconds.
    pub async fn claim_task(
        &self,
        board_id: String,
        task_id: String,
        lease_s: Option<u64>,
    ) -> Result<MobileMessage, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let claimed = engine
                .claim_task(&board_id, &task_id, lease_s, None)
                .await?;
            let snap = engine.board_snapshot(&board_id).await?;
            let att_map = attachment_index(&snap.attachments);
            Ok(convert_message(
                &claimed.task,
                0,
                &snap.actors,
                &snap.me.principal,
                &att_map,
                chrono::Utc::now().timestamp_millis(),
            ))
        })
        .await
    }

    /// Complete a task (auto-claiming first if currently `ready` so 1-tap checkboxes work seamlessly).
    pub async fn complete_task(
        &self,
        board_id: String,
        task_id: String,
        result: Option<String>,
    ) -> Result<MobileMessage, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let detail = engine.get_thread(&board_id, &task_id).await?;
            let now_ms = chrono::Utc::now().timestamp_millis();
            if effective_task_state(&detail.message, now_ms).as_deref() == Some("ready") {
                let _ = engine
                    .claim_task(&board_id, &task_id, Some(300), None)
                    .await?;
            }
            let msg = engine
                .complete_task(&board_id, &task_id, result, None)
                .await?;
            let snap = engine.board_snapshot(&board_id).await?;
            let att_map = attachment_index(&snap.attachments);
            Ok(convert_message(
                &msg,
                0,
                &snap.actors,
                &snap.me.principal,
                &att_map,
                chrono::Utc::now().timestamp_millis(),
            ))
        })
        .await
    }

    /// Mark a task blocked with a reason.
    pub async fn block_task(
        &self,
        board_id: String,
        task_id: String,
        reason: String,
    ) -> Result<MobileMessage, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let msg = engine.block_task(&board_id, &task_id, reason, None).await?;
            let snap = engine.board_snapshot(&board_id).await?;
            let att_map = attachment_index(&snap.attachments);
            Ok(convert_message(
                &msg,
                0,
                &snap.actors,
                &snap.me.principal,
                &att_map,
                chrono::Utc::now().timestamp_millis(),
            ))
        })
        .await
    }

    /// Unblock a blocked task.
    pub async fn unblock_task(
        &self,
        board_id: String,
        task_id: String,
    ) -> Result<MobileMessage, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let msg = engine.unblock_task(&board_id, &task_id, None).await?;
            let snap = engine.board_snapshot(&board_id).await?;
            let att_map = attachment_index(&snap.attachments);
            Ok(convert_message(
                &msg,
                0,
                &snap.actors,
                &snap.me.principal,
                &att_map,
                chrono::Utc::now().timestamp_millis(),
            ))
        })
        .await
    }

    /// Reopen a completed, failed, or canceled task.
    pub async fn reopen_task(
        &self,
        board_id: String,
        task_id: String,
    ) -> Result<MobileMessage, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let msg = engine.reopen_task(&board_id, &task_id, None).await?;
            let snap = engine.board_snapshot(&board_id).await?;
            let att_map = attachment_index(&snap.attachments);
            Ok(convert_message(
                &msg,
                0,
                &snap.actors,
                &snap.me.principal,
                &att_map,
                chrono::Utc::now().timestamp_millis(),
            ))
        })
        .await
    }

    /// Cancel a task with a reason.
    pub async fn cancel_task(
        &self,
        board_id: String,
        task_id: String,
        reason: String,
    ) -> Result<MobileMessage, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let msg = engine
                .cancel_task(&board_id, &task_id, reason, None)
                .await?;
            let snap = engine.board_snapshot(&board_id).await?;
            let att_map = attachment_index(&snap.attachments);
            Ok(convert_message(
                &msg,
                0,
                &snap.actors,
                &snap.me.principal,
                &att_map,
                chrono::Utc::now().timestamp_millis(),
            ))
        })
        .await
    }

    /// Assign or reassign a task (pass `None` to unassign).
    pub async fn assign_task(
        &self,
        board_id: String,
        task_id: String,
        assigned_for: Option<String>,
    ) -> Result<MobileMessage, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let msg = engine
                .assign_task(&board_id, &task_id, assigned_for, None)
                .await?;
            let snap = engine.board_snapshot(&board_id).await?;
            let att_map = attachment_index(&snap.attachments);
            Ok(convert_message(
                &msg,
                0,
                &snap.actors,
                &snap.me.principal,
                &att_map,
                chrono::Utc::now().timestamp_millis(),
            ))
        })
        .await
    }

    /// Open (or create) a 1-to-1 E2EE peer DM board with `peer_pubkey`.
    pub async fn open_peer_dm(
        &self,
        peer_pubkey: String,
        handle: Option<String>,
    ) -> Result<MobileBoardSummary, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let b = engine.open_peer_dm(&peer_pubkey, handle.as_deref()).await?;
            let snap = engine.board_snapshot(&b.board_id).await?;
            Ok(summarize_board(&snap))
        })
        .await
    }

    /// Send a message inside a 1-to-1 E2EE DM board.
    pub async fn send_dm(
        &self,
        dm_board_id: String,
        text: String,
    ) -> Result<MobileMessage, MobileError> {
        self.post_message(dm_board_id, "dm".to_string(), text).await
    }

    /// Mark an inbox thread read or unread.
    pub async fn mark_inbox(
        &self,
        board_id: String,
        thread_id: String,
        read: bool,
    ) -> Result<(), MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let _ = engine.mark_inbox(&board_id, &thread_id, read).await?;
            Ok(())
        })
        .await
    }

    /// Poll committed feed events strictly after `after_seq`.
    pub async fn poll_events(
        &self,
        board_id: String,
        after_seq: i64,
        limit: u32,
    ) -> Result<Vec<MobileFeedEvent>, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let snap = engine.board_snapshot(&board_id).await?;
            let (evs, _cursor) = engine
                .poll_events(
                    &snap.board.board_id,
                    after_seq,
                    limit.clamp(1, 200) as usize,
                )
                .await?;
            Ok(evs
                .iter()
                .map(|ev| convert_feed_event(&snap.board.board_id, ev, &snap.actors))
                .collect())
        })
        .await
    }

    /// Wait reactively for the next board event after `after_seq` (zero polling!), returning `None`
    /// if `timeout_ms` elapses first. Designed for a lightweight Swift `Task` or Kotlin coroutine loop.
    pub async fn wait_next_event(
        &self,
        board_id: String,
        after_seq: i64,
        timeout_ms: u64,
    ) -> Result<Option<MobileFeedEvent>, MobileError> {
        let engine = self.engine.clone();
        self.run(async move {
            let board = engine.resolve_board(&board_id).await?;
            let bid = board.board_id;

            // Subscribe BEFORE checking backlog so events committed concurrently cannot be missed.
            let mut rx = engine.subscribe();

            let (backlog, _) = engine.poll_events(&bid, after_seq, 1).await?;
            if let Some(ev) = backlog.first() {
                let actors = engine.board_snapshot(&bid).await?.actors;
                return Ok(Some(convert_feed_event(&bid, ev, &actors)));
            }

            let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms.max(50));
            loop {
                match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Ok(Ok(update)) if update.board_id == bid => {
                        let (evs, _) = engine.poll_events(&bid, after_seq, 1).await?;
                        if let Some(ev) = evs.first() {
                            let actors = engine.board_snapshot(&bid).await?.actors;
                            return Ok(Some(convert_feed_event(&bid, ev, &actors)));
                        }
                    }
                    Ok(Ok(_)) => continue,
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
                        let (evs, _) = engine.poll_events(&bid, after_seq, 1).await?;
                        if let Some(ev) = evs.first() {
                            let actors = engine.board_snapshot(&bid).await?.actors;
                            return Ok(Some(convert_feed_event(&bid, ev, &actors)));
                        }
                    }
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => return Ok(None),
                    Err(_) => return Ok(None),
                }
            }
        })
        .await
    }

    /// Gracefully shut down the embedded Iroh P2P endpoint when the mobile app terminates.
    pub async fn shutdown(&self) {
        let engine = self.engine.clone();
        if let Ok(rt) = mobile_runtime() {
            let _ = rt
                .spawn(async move {
                    engine.shutdown().await;
                })
                .await;
        }
    }
}

impl AtlifyBoardMobileNode {
    async fn open_internal(
        storage_dir: String,
        handle: Option<String>,
        enable_network: bool,
        lan_only: bool,
    ) -> Result<Self, MobileError> {
        let rt = mobile_runtime()?;
        let dir = PathBuf::from(storage_dir);
        let mut cfg = if !enable_network {
            NodeConfig::local_only(dir)
        } else if lan_only {
            NodeConfig::p2p_lan(dir)
        } else {
            NodeConfig::p2p(dir)
        };
        cfg.handle = handle.filter(|h| !h.trim().is_empty());
        // Don't auto-create a throwaway `default` board on mobile onboarding before the user joins a ticket.
        cfg.default_board = None;

        let engine = rt
            .spawn(async move { BoardEngine::open(cfg).await })
            .await
            .map_err(|e| MobileError::Internal {
                message: format!("mobile runtime join error: {e}"),
            })?
            .map_err(MobileError::from)?;

        Ok(Self { engine })
    }

    async fn run<F, T>(&self, fut: F) -> Result<T, MobileError>
    where
        F: std::future::Future<Output = Result<T, CoreError>> + Send + 'static,
        T: Send + 'static,
    {
        mobile_runtime()?
            .spawn(fut)
            .await
            .map_err(|e| MobileError::Internal {
                message: format!("mobile runtime join error: {e}"),
            })?
            .map_err(MobileError::from)
    }
}

fn summarize_board(snap: &BoardSnapshot) -> MobileBoardSummary {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let open_tasks = snap
        .messages
        .iter()
        .filter(|m| !m.deleted)
        .filter_map(|m| effective_task_state(m, now_ms))
        .filter(|st| !matches!(st.as_str(), "completed" | "canceled" | "failed"))
        .count() as u32;
    let unread_inbox = snap.inbox.iter().filter(|i| i.unread).count() as u32;
    MobileBoardSummary {
        board_id: snap.board.board_id.clone(),
        name: snap.board.name.clone(),
        is_private: snap.board.private,
        epoch: snap.board.current_epoch,
        peer_count: snap.peers.len() as u32,
        open_task_count: open_tasks,
        unread_inbox_count: unread_inbox,
    }
}

fn attachment_index(atts: &[FoldedAttachment]) -> HashMap<&str, &FoldedAttachment> {
    atts.iter().map(|a| (a.id.as_str(), a)).collect()
}

fn convert_message(
    m: &FoldedMessage,
    reply_count: u32,
    actors: &[FoldedActor],
    my_principal: &str,
    att_map: &HashMap<&str, &FoldedAttachment>,
    now_ms: i64,
) -> MobileMessage {
    let reactions = m
        .reactions
        .iter()
        .filter(|(_, who)| !who.is_empty())
        .map(|(emoji, who)| MobileReaction {
            emoji: emoji.clone(),
            count: who.len() as u32,
            reacted_by_me: who.iter().any(|a| a == my_principal),
        })
        .collect();

    let attachments = m
        .attachments
        .iter()
        .filter_map(|v| {
            let id = v
                .as_str()
                .or_else(|| v.get("id").and_then(|x| x.as_str()))?;
            att_map.get(id)
        })
        .map(|a| MobileAttachment {
            id: a.id.clone(),
            name: a.name.clone(),
            mime: a.mime_type.clone(),
            size: a.size.max(0) as u64,
            blake3_hash: a.blake3_hash.clone(),
        })
        .collect();

    let task = m.task.as_ref().map(|t| MobileTaskInfo {
        state: effective_task_state(m, now_ms).unwrap_or_else(|| t.state.clone()),
        assigned_for: t.assigned_for.clone(),
        claimed_by: t.claim.as_ref().map(|c| display_actor(&c.actor, actors)),
        claim_until: t.claim.as_ref().map(|c| c.until.clone()),
        needs: t.needs.clone(),
        result: t.result.clone(),
        reason: t.reason.clone(),
        blocked_reason: t.blocked.as_ref().map(|b| b.reason.clone()),
    });

    MobileMessage {
        msg_id: m.msg_id.clone(),
        channel: m.channel.clone(),
        text: m.text.clone(),
        re: m.re.clone(),
        by_actor: m.by_actor.clone(),
        by_display: display_actor(&m.by_actor, actors),
        created_at: m.created_at.clone(),
        edited_at: m.edited_at.clone(),
        reply_count,
        reactions,
        attachments,
        task,
        local_seq: m.local_seq,
    }
}

fn convert_snapshot(snap: &BoardSnapshot, boards: Vec<MobileBoardSummary>) -> MobileBoardSnapshot {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let att_map = attachment_index(&snap.attachments);

    let task_roots: HashSet<&str> = snap
        .messages
        .iter()
        .filter(|m| !m.deleted && m.task.is_some())
        .map(|m| m.msg_id.as_str())
        .collect();

    let mut reply_counts: HashMap<&str, u32> = HashMap::new();
    for m in &snap.messages {
        if !m.deleted
            && let Some(re) = m.re.as_deref()
        {
            *reply_counts.entry(re).or_insert(0) += 1;
        }
    }

    let mut chat_threads: Vec<MobileMessage> = snap
        .messages
        .iter()
        .filter(|m| !m.deleted && m.re.is_none() && m.task.is_none())
        .map(|m| {
            convert_message(
                m,
                reply_counts.get(m.msg_id.as_str()).copied().unwrap_or(0),
                &snap.actors,
                &snap.me.principal,
                &att_map,
                now_ms,
            )
        })
        .collect();
    chat_threads.sort_by(|a, b| a.created_at.cmp(&b.created_at));

    let mut tasks: Vec<MobileMessage> = snap
        .messages
        .iter()
        .filter(|m| !m.deleted && m.task.is_some())
        .map(|m| {
            convert_message(
                m,
                reply_counts.get(m.msg_id.as_str()).copied().unwrap_or(0),
                &snap.actors,
                &snap.me.principal,
                &att_map,
                now_ms,
            )
        })
        .collect();
    tasks.sort_by_key(|a| std::cmp::Reverse(a.local_seq));

    let channels: Vec<MobileChannel> = snap
        .channels
        .iter()
        .map(|ch| {
            let chat_message_count = snap
                .messages
                .iter()
                .filter(|m| {
                    !m.deleted
                        && m.channel == ch.path
                        && m.task.is_none()
                        && !m.re.as_deref().is_some_and(|re| task_roots.contains(re))
                })
                .count() as u32;
            let thread_count = snap
                .messages
                .iter()
                .filter(|m| {
                    !m.deleted && m.channel == ch.path && m.re.is_none() && m.task.is_none()
                })
                .count() as u32;
            let open_task_count = snap
                .messages
                .iter()
                .filter(|m| !m.deleted && m.channel == ch.path)
                .filter_map(|m| effective_task_state(m, now_ms))
                .filter(|st| !matches!(st.as_str(), "completed" | "canceled" | "failed"))
                .count() as u32;
            MobileChannel {
                path: ch.path.clone(),
                chat_message_count,
                thread_count,
                open_task_count,
                last_seq: ch.last_seq,
            }
        })
        .collect();

    let members: Vec<MobileMember> = snap
        .members
        .iter()
        .filter_map(|m| {
            let pubkey = m.get("pubkey")?.as_str()?.to_string();
            let handle = m
                .get("handle")
                .and_then(|v| v.as_str())
                .unwrap_or("member")
                .to_string();
            let revoked = m.get("revoked").and_then(|v| v.as_bool()).unwrap_or(false);
            Some(MobileMember {
                is_creator: pubkey.eq_ignore_ascii_case(&snap.board.creator_pubkey),
                is_me: pubkey.eq_ignore_ascii_case(&snap.me.pubkey),
                pubkey,
                handle,
                revoked,
            })
        })
        .collect();

    let revoked_pks = revoked_member_pubkeys(&snap.members);
    let agents: Vec<MobileAgent> = snap
        .actors
        .iter()
        .filter(|a| {
            a.kind == "agent"
                && a.via.is_some()
                && !is_actor_revoked(a, &revoked_pks)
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
                .unwrap_or("peer")
                .to_string();
            let is_local = a
                .via
                .as_ref()
                .and_then(|v| v.get("id").and_then(|x| x.as_str()))
                .is_some_and(|id| id == snap.me.principal);
            let pol = if is_local {
                snap.agent_policies
                    .iter()
                    .find(|p| p.profile.eq_ignore_ascii_case(&a.name))
            } else {
                None
            };
            let (role, summary) = if let Some(p) = pol {
                (
                    p.role.clone(),
                    describe_agent_capabilities(&p.can, p.paused),
                )
            } else if let Some(dc) = &a.delegation_can {
                let paused = dc.is_empty();
                (
                    classify_role_from_can(dc, paused),
                    describe_agent_capabilities(dc, paused),
                )
            } else {
                (
                    "unrestricted".into(),
                    format!("inherits @{via}'s board permissions"),
                )
            };
            MobileAgent {
                profile: a.name.clone(),
                via,
                is_local,
                role,
                summary,
            }
        })
        .collect();

    let direct_messages: Vec<MobileDmSummary> = snap
        .direct_messages
        .iter()
        .map(|d| MobileDmSummary {
            board_id: d.board_id.clone(),
            kind: d.kind.clone(),
            target_id: d.target_id.clone(),
            label: d.label.clone(),
            subtitle: d.subtitle.clone(),
            message_count: d.message_count.max(0) as u32,
            last_text: d.last_message_preview.clone(),
            last_at: d.last_message_at.clone(),
        })
        .collect();

    let inbox: Vec<MobileInboxItem> = snap
        .inbox
        .iter()
        .map(|i| MobileInboxItem {
            is_task: task_roots.contains(i.thread_id.as_str()),
            thread_id: i.thread_id.clone(),
            channel: i.channel.clone(),
            reason: i.reason.clone(),
            latest_by: i.latest_by.clone(),
            latest_text: i.latest_text.clone(),
            latest_at: i.updated_at.clone(),
            unread: i.unread,
        })
        .collect();

    let max_local_seq = snap
        .recent_events
        .iter()
        .map(|e| e.local_seq)
        .chain(snap.messages.iter().map(|m| m.local_seq))
        .max()
        .unwrap_or(0);

    MobileBoardSnapshot {
        board: summarize_board(snap),
        me: MobileIdentity {
            pubkey: snap.me.pubkey.clone(),
            principal: snap.me.principal.clone(),
            handle: snap.me.handle.clone(),
            endpoint_id: snap.me.endpoint_id.clone(),
        },
        boards,
        channels,
        chat_threads,
        tasks,
        members,
        agents,
        direct_messages,
        inbox,
        connected_peers: snap.peers.len() as u32,
        max_local_seq,
    }
}

fn convert_feed_event(
    board_id: &str,
    ev: &FoldedFeedEvent,
    actors: &[FoldedActor],
) -> MobileFeedEvent {
    let by_display = ev
        .by_actor
        .as_deref()
        .map(|a| display_actor(a, actors))
        .unwrap_or_else(|| "peer".into());
    let text_preview = ev
        .after_msg
        .as_ref()
        .map(|m| m.text.clone())
        .or_else(|| {
            ev.payload
                .get("text")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .unwrap_or_default();
    let thread_id = ev
        .after_msg
        .as_ref()
        .map(|m| m.re.clone().unwrap_or_else(|| m.msg_id.clone()))
        .or_else(|| ev.msg_id.clone());

    MobileFeedEvent {
        board_id: board_id.to_string(),
        event_id: ev.event_id.clone(),
        event_type: ev.event_type.clone(),
        channel: ev.channel.clone(),
        msg_id: ev.msg_id.clone(),
        thread_id,
        by_display,
        text_preview,
        created_at: ev.created_at.clone(),
        local_seq: ev.local_seq,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mobile_ffi_p2p_join_chat_tasks_dms_and_reactive_wait() {
        let dir = tempfile::tempdir().unwrap();
        let alice_dir = dir.path().join("alice");
        let bob_dir = dir.path().join("bob");

        let alice = AtlifyBoardMobileNode::open_lan(
            alice_dir.to_string_lossy().into_owned(),
            Some("alice".into()),
        )
        .await
        .expect("open alice mobile node");
        let bob = AtlifyBoardMobileNode::open_lan(
            bob_dir.to_string_lossy().into_owned(),
            Some("bob".into()),
        )
        .await
        .expect("open bob mobile node");

        let board = alice
            .create_board("roadtest".into(), true)
            .await
            .expect("create board");
        let msg = alice
            .post_message(
                board.board_id.clone(),
                "general".into(),
                "Hello from iOS/Android BoltFFI!".into(),
            )
            .await
            .expect("post message");
        let _reply = alice
            .reply_message(
                board.board_id.clone(),
                msg.msg_id.clone(),
                "Thread reply works too".into(),
            )
            .await
            .expect("reply message");
        let reacted = alice
            .toggle_reaction(board.board_id.clone(), msg.msg_id.clone(), "🚀".into())
            .await
            .expect("react");
        assert!(
            reacted
                .reactions
                .iter()
                .any(|r| r.emoji == "🚀" && r.count == 1 && r.reacted_by_me)
        );

        let task = alice
            .create_task(
                board.board_id.clone(),
                "issues".into(),
                "Verify mobile task separation".into(),
                Some("bob".into()),
            )
            .await
            .expect("create task");
        assert_eq!(task.task.as_ref().unwrap().state, "ready");

        // Complete directly from `ready` (1-tap mobile UX auto-claims first)
        let done = alice
            .complete_task(
                board.board_id.clone(),
                task.msg_id.clone(),
                Some("Verified on mobile".into()),
            )
            .await
            .expect("complete task");
        assert_eq!(done.task.as_ref().unwrap().state, "completed");

        // Mint invite and join from Bob's mobile node over localhost Iroh QUIC
        let ticket = alice
            .create_invite(board.board_id.clone(), Some(3600))
            .await
            .expect("create invite");
        let joined = bob.join_invite(ticket).await.expect("bob join");
        assert_eq!(joined.board_id, board.board_id);

        let bob_snap = bob
            .snapshot(board.board_id.clone())
            .await
            .expect("bob snap");
        // Chat threads and tasks are cleanly separated in MobileBoardSnapshot
        assert_eq!(bob_snap.chat_threads.len(), 1);
        assert_eq!(bob_snap.chat_threads[0].msg_id, msg.msg_id);
        assert_eq!(bob_snap.chat_threads[0].reply_count, 1);
        assert_eq!(bob_snap.tasks.len(), 1);
        assert_eq!(bob_snap.tasks[0].msg_id, task.msg_id);
        assert!(
            !bob_snap
                .chat_threads
                .iter()
                .any(|m| m.msg_id == task.msg_id),
            "tasks must never leak into mobile chat_threads"
        );

        // Verify reactive wait_next_event wakes when a new message arrives
        let seq_before = bob_snap.max_local_seq;
        let _new_msg = bob
            .post_message(
                board.board_id.clone(),
                "general".into(),
                "Second message for event watcher".into(),
            )
            .await
            .expect("bob post");
        let next_ev = bob
            .wait_next_event(board.board_id.clone(), seq_before, 2000)
            .await
            .expect("wait_next_event");
        assert!(next_ev.is_some());

        // Verify 1-to-1 peer DM open + send
        let alice_id = alice.whoami().await;
        let dm = bob
            .open_peer_dm(alice_id.pubkey, Some("alice".into()))
            .await
            .expect("open peer dm");
        let dm_msg = bob
            .send_dm(dm.board_id.clone(), "Private mobile ping".into())
            .await
            .expect("send dm");
        assert_eq!(dm_msg.text, "Private mobile ping");

        alice.shutdown().await;
        bob.shutdown().await;
    }
}
