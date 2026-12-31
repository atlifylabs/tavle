use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use atlify_board_core::{
    BoardEngine, BoardSnapshot, CoreResult, NodeClient, NodeConfig, PostInput, ReplyInput,
    TaskCreateInput,
};
use atlify_board_storage::BoardInfo;

#[derive(Clone)]
pub enum UiBackend {
    Embedded {
        engine: Arc<BoardEngine>,
        default_board: String,
    },
    Remote {
        client: NodeClient,
        default_board: String,
        storage_dir: PathBuf,
    },
}

#[derive(Debug, Clone)]
pub struct UiLaunchConfig {
    pub storage: PathBuf,
    pub board: Option<String>,
    pub url: Option<String>,
    pub token: Option<String>,
    pub handle: Option<String>,
    pub network: bool,
    pub dark: bool,
    pub title: Option<String>,
}

impl UiBackend {
    pub async fn connect(cfg: &UiLaunchConfig) -> Result<Self> {
        // 1. Explicit remote HTTP URL
        if let Some(url) = &cfg.url {
            let tok = cfg
                .token
                .clone()
                .or_else(|| {
                    let meta_path = cfg.storage.join("node.json");
                    std::fs::read_to_string(meta_path)
                        .ok()
                        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                        .and_then(|v| v["auth_token"].as_str().map(str::to_string))
                })
                .unwrap_or_default();
            let board = cfg.board.clone().unwrap_or_else(|| "default".into());
            let client = NodeClient::new(url, tok, &board);
            let _ = client.health().await?;
            return Ok(Self::Remote {
                client,
                default_board: board,
                storage_dir: cfg.storage.clone(),
            });
        }

        // 2. Auto-discover running local `atlify-board start` node on the same storage dir
        if let Some((client, meta)) = NodeClient::probe_storage(&cfg.storage).await {
            let board = cfg.board.clone().unwrap_or(meta.board_id);
            return Ok(Self::Remote {
                client,
                default_board: board,
                storage_dir: cfg.storage.clone(),
            });
        }

        // 3. Otherwise boot full in-process Rust Iroh P2P BoardEngine (single binary, zero external daemon!)
        let mut node_cfg = if cfg.network {
            NodeConfig::p2p(&cfg.storage)
        } else {
            NodeConfig::local_only(&cfg.storage)
        };
        node_cfg.handle = cfg.handle.clone();
        node_cfg.default_board = cfg.board.clone().or_else(|| Some("default".into()));
        let engine = BoardEngine::open(node_cfg).await?;
        let board = cfg
            .board
            .clone()
            .or_else(|| {
                engine
                    .list_boards()
                    .ok()
                    .and_then(|b| b.first().map(|x| x.board_id.clone()))
            })
            .unwrap_or_else(|| "default".into());
        Ok(Self::Embedded {
            engine,
            default_board: board,
        })
    }

    pub fn from_engine(engine: Arc<BoardEngine>, board: impl Into<String>) -> Self {
        Self::Embedded {
            engine,
            default_board: board.into(),
        }
    }

    pub fn default_board(&self) -> &str {
        match self {
            Self::Embedded { default_board, .. } | Self::Remote { default_board, .. } => {
                default_board
            }
        }
    }

    pub fn subtitle(&self) -> String {
        match self {
            Self::Embedded { engine, .. } => engine
                .network
                .endpoint_id()
                .map(|ep| format!("iroh://{}", crate::theme::short_id(&ep.to_string())))
                .unwrap_or_else(|| "local-only".into()),
            Self::Remote { client, .. } => client
                .base_url
                .trim_start_matches("http://")
                .trim_start_matches("https://")
                .to_string(),
        }
    }

    pub fn storage_dir(&self) -> PathBuf {
        match self {
            Self::Embedded { engine, .. } => engine.storage_dir.clone(),
            Self::Remote { storage_dir, .. } => storage_dir.clone(),
        }
    }

    pub fn is_embedded(&self) -> bool {
        matches!(self, Self::Embedded { .. })
    }

    /// Generate a ready-to-paste shell command to connect any standalone CLI agent (e.g. `agy`)
    /// directly to this atlify-board node as `profile`, with zero custom harness.
    pub fn agent_cli_snippet(&self, board_id: &str, profile: &str) -> String {
        let prompt = format!(
            "You are {profile} on atlify-board. Use the atlify-board CLI (`atlify-board wait --mentions --threads --stateful --with-thread --json`, `atlify-board read`, `atlify-board reply`, `atlify-board dm send`, `atlify-board tasks`) to collaborate."
        );
        if cfg!(target_os = "windows") {
            match self {
                Self::Remote { client, .. } => format!(
                    "$env:ATLIFY_BOARD_URL = '{}'; $env:ATLIFY_BOARD_TOKEN = '{}'; $env:ATLIFY_BOARD_ID = '{}'; $env:ATLIFY_BOARD_PROFILE = '{}'\n\
                     agy -i \"{}\"",
                    client.base_url, client.auth_token, board_id, profile, prompt
                ),
                Self::Embedded { engine, .. } => format!(
                    "$env:ATLIFY_BOARD_STORAGE = '{}'; $env:ATLIFY_BOARD_ID = '{}'; $env:ATLIFY_BOARD_PROFILE = '{}'\n\
                     agy -i \"{}\"",
                    engine.storage_dir.display(),
                    board_id,
                    profile,
                    prompt
                ),
            }
        } else {
            match self {
                Self::Remote { client, .. } => format!(
                    "export ATLIFY_BOARD_URL='{}' ATLIFY_BOARD_TOKEN='{}' ATLIFY_BOARD_ID='{}' ATLIFY_BOARD_PROFILE='{}'\n\
                     agy -i \"{}\"",
                    client.base_url, client.auth_token, board_id, profile, prompt
                ),
                Self::Embedded { engine, .. } => format!(
                    "export ATLIFY_BOARD_STORAGE='{}' ATLIFY_BOARD_ID='{}' ATLIFY_BOARD_PROFILE='{}'\n\
                     agy -i \"{}\"",
                    engine.storage_dir.display(),
                    board_id,
                    profile,
                    prompt
                ),
            }
        }
    }

    pub async fn snapshot(&self, board: &str) -> CoreResult<BoardSnapshot> {
        match self {
            Self::Embedded { engine, .. } => engine.board_snapshot(board).await,
            Self::Remote { client, .. } => client.snapshot(board).await,
        }
    }

    pub async fn post(&self, board: &str, input: PostInput) -> CoreResult<String> {
        let m = match self {
            Self::Embedded { engine, .. } => engine.post(board, input).await?,
            Self::Remote { client, .. } => client.post(board, &input).await?,
        };
        Ok(m.msg_id)
    }

    pub async fn reply(&self, board: &str, input: ReplyInput) -> CoreResult<String> {
        let m = match self {
            Self::Embedded { engine, .. } => engine.reply(board, input).await?,
            Self::Remote { client, .. } => client.reply(board, &input).await?,
        };
        Ok(m.msg_id)
    }

    pub async fn edit_message(
        &self,
        board: &str,
        msg_id: &str,
        text: String,
        profile: Option<&str>,
    ) -> CoreResult<()> {
        match self {
            Self::Embedded { engine, .. } => {
                let _ = engine.edit_message(board, msg_id, text, profile).await?;
            }
            Self::Remote { client, .. } => {
                let _ = client.edit(board, msg_id, &text, profile).await?;
            }
        }
        Ok(())
    }

    pub async fn delete_message(&self, board: &str, msg_id: &str) -> CoreResult<()> {
        match self {
            Self::Embedded { engine, .. } => engine.delete_message(board, msg_id, None).await,
            Self::Remote { client, .. } => {
                let _ = client.delete_message(board, msg_id).await?;
                Ok(())
            }
        }
    }

    pub async fn toggle_reaction(
        &self,
        board: &str,
        msg_id: &str,
        emoji: &str,
        profile: Option<&str>,
    ) -> CoreResult<()> {
        match self {
            Self::Embedded { engine, .. } => {
                let _ = engine
                    .toggle_reaction(board, msg_id, emoji, profile)
                    .await?;
            }
            Self::Remote { client, .. } => {
                let _ = client.react(board, msg_id, emoji, profile).await?;
            }
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub async fn add_label(
        &self,
        board: &str,
        msg_id: &str,
        key: String,
        val: String,
        profile: Option<&str>,
    ) -> CoreResult<()> {
        let mut set = BTreeMap::new();
        set.insert(key, val);
        match self {
            Self::Embedded { engine, .. } => {
                let _ = engine
                    .set_labels(board, msg_id, set, vec![], profile)
                    .await?;
            }
            Self::Remote { client, .. } => {
                let _ = client.label(board, msg_id, set, vec![], profile).await?;
            }
        }
        Ok(())
    }

    pub async fn remove_label(
        &self,
        board: &str,
        msg_id: &str,
        key: String,
        profile: Option<&str>,
    ) -> CoreResult<()> {
        match self {
            Self::Embedded { engine, .. } => {
                let _ = engine
                    .set_labels(board, msg_id, BTreeMap::new(), vec![key], profile)
                    .await?;
            }
            Self::Remote { client, .. } => {
                let _ = client
                    .label(board, msg_id, BTreeMap::new(), vec![key], profile)
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn upload_attachment(
        &self,
        board: &str,
        data: Vec<u8>,
        name: String,
        mime: String,
        profile: Option<&str>,
    ) -> CoreResult<String> {
        let att = match self {
            Self::Embedded { engine, .. } => {
                engine
                    .upload_attachment(board, data, name, mime, profile)
                    .await?
            }
            Self::Remote { client, .. } => {
                client
                    .upload_attachment(board, data, &name, &mime, profile)
                    .await?
            }
        };
        Ok(att.id)
    }

    pub async fn set_typing(
        &self,
        board: &str,
        thread_id: &str,
        status: Option<&str>,
        profile: Option<&str>,
    ) -> CoreResult<()> {
        match self {
            Self::Embedded { engine, .. } => {
                let _ = engine
                    .set_typing(board, thread_id, status.map(str::to_string), profile)
                    .await?;
            }
            Self::Remote { client, .. } => {
                let _ = client.set_typing(board, thread_id, status, profile).await?;
            }
        }
        Ok(())
    }

    pub async fn create_channel(
        &self,
        board: &str,
        channel: &str,
        profile: Option<&str>,
    ) -> CoreResult<()> {
        match self {
            Self::Embedded { engine, .. } => {
                let _ = engine.create_channel(board, channel, profile).await?;
            }
            Self::Remote { client, .. } => {
                let _ = client.create_channel(board, channel, profile).await?;
            }
        }
        Ok(())
    }

    pub async fn create_task(&self, board: &str, input: TaskCreateInput) -> CoreResult<String> {
        let m = match self {
            Self::Embedded { engine, .. } => engine.create_task(board, input).await?,
            Self::Remote { client, .. } => client.create_task(board, &input).await?,
        };
        Ok(m.msg_id)
    }

    pub async fn task_action(
        &self,
        board: &str,
        task_id: &str,
        action: &str,
        note: Option<String>,
        profile: Option<&str>,
    ) -> CoreResult<()> {
        match (self, action) {
            (Self::Embedded { engine, .. }, "claim") => {
                let _ = engine
                    .claim_task(board, task_id, Some(900), profile)
                    .await?;
            }
            (Self::Embedded { engine, .. }, "complete") => {
                let _ = engine.complete_task(board, task_id, note, profile).await?;
            }
            (Self::Embedded { engine, .. }, "release") => {
                let _ = engine.release_task(board, task_id, profile).await?;
            }
            (Self::Embedded { engine, .. }, "fail") => {
                let _ = engine
                    .fail_task(
                        board,
                        task_id,
                        note.unwrap_or_else(|| "failed".into()),
                        profile,
                    )
                    .await?;
            }
            (Self::Embedded { engine, .. }, "block") => {
                let _ = engine
                    .block_task(
                        board,
                        task_id,
                        note.unwrap_or_else(|| "blocked".into()),
                        profile,
                    )
                    .await?;
            }
            (Self::Embedded { engine, .. }, "unblock") => {
                let _ = engine.unblock_task(board, task_id, profile).await?;
            }
            (Self::Embedded { engine, .. }, "assign") => {
                let _ = engine.assign_task(board, task_id, note, profile).await?;
            }
            (Self::Embedded { engine, .. }, "reopen") => {
                let _ = engine.reopen_task(board, task_id, profile).await?;
            }
            (Self::Embedded { engine, .. }, "cancel") => {
                let _ = engine
                    .cancel_task(
                        board,
                        task_id,
                        note.unwrap_or_else(|| "canceled".into()),
                        profile,
                    )
                    .await?;
            }
            (Self::Remote { client, .. }, "claim") => {
                let _ = client
                    .claim_task(board, task_id, Some(900), profile)
                    .await?;
            }
            (Self::Remote { client, .. }, "complete") => {
                let _ = client
                    .complete_task(board, task_id, note.as_deref(), profile)
                    .await?;
            }
            (Self::Remote { client, .. }, "release") => {
                let _ = client.release_task(board, task_id, profile).await?;
            }
            (Self::Remote { client, .. }, "fail") => {
                let _ = client
                    .fail_task(board, task_id, note.as_deref().unwrap_or("failed"), profile)
                    .await?;
            }
            (Self::Remote { client, .. }, "block") => {
                let _ = client
                    .block_task(
                        board,
                        task_id,
                        note.as_deref().unwrap_or("blocked"),
                        profile,
                    )
                    .await?;
            }
            (Self::Remote { client, .. }, "unblock") => {
                let _ = client.unblock_task(board, task_id, profile).await?;
            }
            (Self::Remote { client, .. }, "assign") => {
                let _ = client
                    .assign_task(board, task_id, note.as_deref(), profile)
                    .await?;
            }
            (Self::Remote { client, .. }, "reopen") => {
                let _ = client.reopen_task(board, task_id, profile).await?;
            }
            (Self::Remote { client, .. }, "cancel") => {
                let _ = client
                    .cancel_task(
                        board,
                        task_id,
                        note.as_deref().unwrap_or("canceled"),
                        profile,
                    )
                    .await?;
            }
            _ => {}
        }
        Ok(())
    }

    pub async fn sync(&self, board: &str) -> CoreResult<usize> {
        match self {
            Self::Embedded { engine, .. } => {
                let res = engine.sync_board(board).await?;
                Ok(res.len())
            }
            Self::Remote { client, .. } => {
                let v = client.sync(board).await?;
                Ok(v["results"].as_array().map(|a| a.len()).unwrap_or(0))
            }
        }
    }

    pub async fn create_invite(&self, board: &str) -> CoreResult<String> {
        match self {
            Self::Embedded { engine, .. } => {
                let (_, ticket) = engine.create_invite(board, None, None, None).await?;
                Ok(ticket)
            }
            Self::Remote { client, .. } => {
                let v = client.invite(board, None).await?;
                Ok(v["ticket"].as_str().unwrap_or("").to_string())
            }
        }
    }

    pub async fn join_ticket(&self, ticket: &str, blind: bool) -> CoreResult<BoardInfo> {
        match self {
            Self::Embedded { engine, .. } => {
                let (b, _) = engine.join_by_ticket(ticket, blind).await?;
                Ok(b)
            }
            Self::Remote { client, .. } => {
                let v = client.join(ticket, blind).await?;
                serde_json::from_value(v["board"].clone())
                    .map_err(|e| atlify_board_core::CoreError::Internal(e.to_string()))
            }
        }
    }

    pub async fn create_board(&self, name: &str, private: bool) -> CoreResult<BoardInfo> {
        match self {
            Self::Embedded { engine, .. } => engine.ensure_board(name, private, None).await,
            Self::Remote { client, .. } => client.create_board(name, private).await,
        }
    }

    pub async fn download_attachment(&self, board: &str, att_id: &str) -> CoreResult<Vec<u8>> {
        match self {
            Self::Embedded { engine, .. } => Ok(engine.download_attachment(board, att_id).await?.1),
            Self::Remote { client, .. } => client.download_attachment(board, att_id).await,
        }
    }

    pub async fn follow(&self, board: &str, target: &str) -> CoreResult<()> {
        match self {
            Self::Embedded { engine, .. } => {
                let _ = engine.follow(board, target).await?;
            }
            Self::Remote { client, .. } => {
                let _ = client.follow(board, target).await?;
            }
        }
        Ok(())
    }

    pub async fn unfollow(&self, board: &str, target: &str) -> CoreResult<()> {
        match self {
            Self::Embedded { engine, .. } => {
                let _ = engine.unfollow(board, target).await?;
            }
            Self::Remote { client, .. } => {
                let _ = client.unfollow(board, target).await?;
            }
        }
        Ok(())
    }

    pub async fn mark_read(&self, board: &str, thread_id: &str, read: bool) -> CoreResult<()> {
        match self {
            Self::Embedded { engine, .. } => {
                let _ = engine.mark_inbox(board, thread_id, read).await?;
            }
            Self::Remote { client, .. } => {
                let _ = client.mark_inbox(board, thread_id, read).await?;
            }
        }
        Ok(())
    }

    pub async fn create_grant(
        &self,
        board: &str,
        principals: Vec<serde_json::Value>,
        can: BTreeMap<String, serde_json::Value>,
        profile: Option<&str>,
    ) -> CoreResult<String> {
        let g = match self {
            Self::Embedded { engine, .. } => {
                engine.create_grant(board, principals, can, profile).await?
            }
            Self::Remote { client, .. } => {
                client.create_grant(board, principals, can, profile).await?
            }
        };
        Ok(g.id)
    }

    pub async fn revoke_grant(
        &self,
        board: &str,
        grant_id: &str,
        profile: Option<&str>,
    ) -> CoreResult<()> {
        match self {
            Self::Embedded { engine, .. } => {
                engine.revoke_grant(board, grant_id, profile).await?;
            }
            Self::Remote { client, .. } => {
                client.revoke_grant(board, grant_id, profile).await?;
            }
        }
        Ok(())
    }

    pub async fn revoke_member(&self, board: &str, pubkey: &str) -> CoreResult<u32> {
        match self {
            Self::Embedded { engine, .. } => engine.revoke_member(board, pubkey).await,
            Self::Remote { client, .. } => client.revoke_member(board, pubkey).await,
        }
    }

    pub async fn set_agent_policy(
        &self,
        board: &str,
        profile: String,
        role: Option<String>,
        can: Option<BTreeMap<String, Vec<String>>>,
        paused: bool,
    ) -> CoreResult<atlify_board_core::AgentPolicy> {
        match self {
            Self::Embedded { engine, .. } => {
                engine
                    .set_agent_policy(board, &profile, role.as_deref(), can, paused, None)
                    .await
            }
            Self::Remote { client, .. } => {
                client
                    .set_agent_policy(board, &profile, role.as_deref(), can, paused, None)
                    .await
            }
        }
    }

    pub async fn remove_agent_policy(&self, board: &str, profile: String) -> CoreResult<()> {
        match self {
            Self::Embedded { engine, .. } => engine.remove_agent_policy(board, &profile).await,
            Self::Remote { client, .. } => client.remove_agent_policy(board, &profile).await,
        }
    }

    pub async fn issue_delegation(
        &self,
        profile: String,
        can: BTreeMap<String, Vec<String>>,
        board_id: Option<String>,
        expires_in_s: Option<u64>,
    ) -> CoreResult<String> {
        match self {
            Self::Embedded { engine, .. } => {
                let (_, token, _) = engine
                    .issue_delegation(
                        profile,
                        atlify_board_core::DelegationKind::Agent,
                        can,
                        board_id,
                        expires_in_s,
                    )
                    .await?;
                Ok(token)
            }
            Self::Remote { client, .. } => {
                client
                    .issue_delegation(&profile, can, board_id.as_deref(), expires_in_s)
                    .await
            }
        }
    }

    pub async fn open_peer_dm(&self, pubkey: &str, handle: Option<&str>) -> CoreResult<BoardInfo> {
        match self {
            Self::Embedded { engine, .. } => engine.open_peer_dm(pubkey, handle).await,
            Self::Remote { client, .. } => client.open_peer_dm(pubkey, handle).await,
        }
    }

    pub async fn open_agent_dm(&self, profile: &str) -> CoreResult<BoardInfo> {
        match self {
            Self::Embedded { engine, .. } => engine.open_agent_dm(profile).await,
            Self::Remote { client, .. } => client.open_agent_dm(profile).await,
        }
    }
}
