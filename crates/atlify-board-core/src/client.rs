use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use reqwest::Client;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use atlify_board_identity::PeerBootstrap;
use atlify_board_storage::{
    BoardInfo, BoardPeer,
    fold::{FoldedAttachment, FoldedChannel, FoldedFeedEvent, FoldedMessage},
};

use crate::error::{CoreError, CoreResult};
use crate::types::{
    BoardSnapshot, DoctorReport, NodeServerMeta, PostInput, ReplyInput, TaskClaimResult,
    TaskCreateInput, ThreadDetail, ThreadSummary, TypingEntry, WhoAmI,
};

/// Pure-Rust HTTP client for talking to a running `atlify-board start` / `atlify-board-daemon` node.
#[derive(Clone)]
pub struct NodeClient {
    http: Client,
    stream_http: Client,
    pub base_url: String,
    pub auth_token: String,
    pub default_board: String,
}

impl NodeClient {
    pub fn new(
        base_url: impl Into<String>,
        auth_token: impl Into<String>,
        default_board: impl Into<String>,
    ) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .expect("reqwest client");
        let stream_http = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("reqwest stream client");
        Self {
            http,
            stream_http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            auth_token: auth_token.into(),
            default_board: default_board.into(),
        }
    }

    /// Discover a live running node from `<storage>/node.json` and verify `/api/v1/health`.
    pub async fn probe_storage(storage_dir: &Path) -> Option<(Self, NodeServerMeta)> {
        let meta_path = storage_dir.join("node.json");
        let raw = std::fs::read_to_string(&meta_path).ok()?;
        let meta: NodeServerMeta = serde_json::from_str(&raw).ok()?;
        let client = Self::new(
            meta.http_url.clone(),
            meta.auth_token.clone(),
            meta.board_id.clone(),
        );
        let ok = client
            .health()
            .await
            .ok()
            .and_then(|v| v.get("ok").and_then(|b| b.as_bool()))
            .unwrap_or(false);
        if ok { Some((client, meta)) } else { None }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    async fn parse_json<T: DeserializeOwned>(resp: reqwest::Response) -> CoreResult<T> {
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| CoreError::Internal(format!("http read: {e}")))?;
        if !status.is_success() {
            let msg = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|v| {
                    v.pointer("/error/message")
                        .and_then(|s| s.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| format!("HTTP {status}"));
            return Err(match status.as_u16() {
                404 => CoreError::NotFound(msg),
                403 => CoreError::Forbidden(msg),
                409 => CoreError::Conflict(msg),
                400 => CoreError::BadRequest(msg),
                503 => CoreError::QuorumUnavailable(msg),
                _ => CoreError::Internal(msg),
            });
        }
        serde_json::from_slice(&bytes).map_err(|e| CoreError::Internal(format!("json decode: {e}")))
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> CoreResult<T> {
        let resp = self
            .http
            .get(self.url(path))
            .header("x-atlify-board-token", &self.auth_token)
            .send()
            .await
            .map_err(|e| CoreError::Internal(format!("http get {path}: {e}")))?;
        Self::parse_json(resp).await
    }

    async fn post_json<T: DeserializeOwned>(&self, path: &str, body: &Value) -> CoreResult<T> {
        let resp = self
            .http
            .post(self.url(path))
            .header("x-atlify-board-token", &self.auth_token)
            .json(body)
            .send()
            .await
            .map_err(|e| CoreError::Internal(format!("http post {path}: {e}")))?;
        Self::parse_json(resp).await
    }

    async fn patch_json<T: DeserializeOwned>(&self, path: &str, body: &Value) -> CoreResult<T> {
        let resp = self
            .http
            .patch(self.url(path))
            .header("x-atlify-board-token", &self.auth_token)
            .json(body)
            .send()
            .await
            .map_err(|e| CoreError::Internal(format!("http patch {path}: {e}")))?;
        Self::parse_json(resp).await
    }

    async fn delete_json<T: DeserializeOwned>(&self, path: &str) -> CoreResult<T> {
        let resp = self
            .http
            .delete(self.url(path))
            .header("x-atlify-board-token", &self.auth_token)
            .send()
            .await
            .map_err(|e| CoreError::Internal(format!("http delete {path}: {e}")))?;
        Self::parse_json(resp).await
    }

    pub async fn health(&self) -> CoreResult<Value> {
        self.get_json("/api/v1/health").await
    }

    pub async fn whoami(&self) -> CoreResult<WhoAmI> {
        self.get_json("/api/v1/whoami").await
    }

    pub async fn doctor(&self) -> CoreResult<DoctorReport> {
        self.get_json("/api/v1/doctor").await
    }

    pub async fn shutdown(&self) -> CoreResult<Value> {
        self.post_json("/api/v1/shutdown", &json!({})).await
    }

    pub async fn snapshot(&self, board: &str) -> CoreResult<BoardSnapshot> {
        self.get_json(&format!("/api/v1/boards/{board}/snapshot"))
            .await
    }

    pub async fn list_boards(&self) -> CoreResult<Vec<BoardInfo>> {
        let v: Value = self.get_json("/api/v1/boards").await?;
        serde_json::from_value(v["boards"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn create_board(&self, name: &str, private: bool) -> CoreResult<BoardInfo> {
        let v: Value = self
            .post_json(
                "/api/v1/boards",
                &json!({ "name": name, "private": private }),
            )
            .await?;
        serde_json::from_value(v["board"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn invite(&self, board: &str, expires_in_s: Option<u64>) -> CoreResult<Value> {
        self.post_json(
            &format!("/api/v1/boards/{board}/invite"),
            &json!({ "expires_in_s": expires_in_s }),
        )
        .await
    }

    pub async fn join(&self, ticket: &str, blind: bool) -> CoreResult<Value> {
        self.post_json("/api/v1/join", &json!({ "ticket": ticket, "blind": blind }))
            .await
    }

    pub async fn list_peers(&self, board: &str) -> CoreResult<Vec<BoardPeer>> {
        let v: Value = self
            .get_json(&format!("/api/v1/boards/{board}/peers"))
            .await?;
        serde_json::from_value(v["peers"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn add_peer(
        &self,
        board: &str,
        boot: PeerBootstrap,
        quorum: bool,
    ) -> CoreResult<Value> {
        self.post_json(
            &format!("/api/v1/boards/{board}/peers"),
            &json!({
                "endpoint_id": boot.endpoint_id,
                "relay_url": boot.relay_url,
                "direct_addrs": boot.direct_addrs,
                "quorum": quorum,
            }),
        )
        .await
    }

    pub async fn sync(&self, board: &str) -> CoreResult<Value> {
        self.post_json(&format!("/api/v1/boards/{board}/sync"), &json!({}))
            .await
    }

    pub async fn list_channels(&self, board: &str) -> CoreResult<Vec<FoldedChannel>> {
        let v: Value = self
            .get_json(&format!("/api/v1/boards/{board}/channels"))
            .await?;
        serde_json::from_value(v["channels"].clone())
            .map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn create_channel(
        &self,
        board: &str,
        channel: &str,
        profile: Option<&str>,
    ) -> CoreResult<FoldedChannel> {
        let v: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/channels"),
                &json!({ "channel": channel, "profile": profile }),
            )
            .await?;
        serde_json::from_value(v["channel"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn post(&self, board: &str, input: &PostInput) -> CoreResult<FoldedMessage> {
        let v: Value = self
            .post_json(&format!("/api/v1/boards/{board}/messages"), &json!(input))
            .await?;
        serde_json::from_value(v["message"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn reply(&self, board: &str, input: &ReplyInput) -> CoreResult<FoldedMessage> {
        let id = input.re.trim_start_matches('#');
        let v: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/messages/{id}/reply"),
                &json!(input),
            )
            .await?;
        serde_json::from_value(v["message"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn edit(
        &self,
        board: &str,
        msg_id: &str,
        text: &str,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let id = msg_id.trim_start_matches('#');
        let v: Value = self
            .patch_json(
                &format!("/api/v1/boards/{board}/messages/{id}"),
                &json!({ "text": text, "profile": profile }),
            )
            .await?;
        serde_json::from_value(v["message"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn delete_message(&self, board: &str, msg_id: &str) -> CoreResult<Value> {
        let id = msg_id.trim_start_matches('#');
        self.delete_json(&format!("/api/v1/boards/{board}/messages/{id}"))
            .await
    }

    pub async fn react(
        &self,
        board: &str,
        msg_id: &str,
        emoji: &str,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let id = msg_id.trim_start_matches('#');
        let v: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/messages/{id}/react"),
                &json!({ "emoji": emoji, "profile": profile }),
            )
            .await?;
        serde_json::from_value(v["message"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn label(
        &self,
        board: &str,
        msg_id: &str,
        set: BTreeMap<String, String>,
        unset: Vec<String>,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let id = msg_id.trim_start_matches('#');
        let v: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/messages/{id}/labels"),
                &json!({ "set": set, "unset": unset, "profile": profile }),
            )
            .await?;
        serde_json::from_value(v["message"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn list_threads(
        &self,
        board: &str,
        channel: Option<&str>,
        text: Option<&str>,
    ) -> CoreResult<Vec<ThreadSummary>> {
        let mut qs = Vec::new();
        if let Some(c) = channel {
            qs.push(format!("channel={c}"));
        }
        if let Some(t) = text {
            qs.push(format!("text={t}"));
        }
        let suffix = if qs.is_empty() {
            String::new()
        } else {
            format!("?{}", qs.join("&"))
        };
        let v: Value = self
            .get_json(&format!("/api/v1/boards/{board}/threads{suffix}"))
            .await?;
        serde_json::from_value(v["threads"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn get_thread(&self, board: &str, msg_id: &str) -> CoreResult<ThreadDetail> {
        let id = msg_id.trim_start_matches('#');
        self.get_json(&format!("/api/v1/boards/{board}/threads/{id}"))
            .await
    }

    pub async fn set_typing(
        &self,
        board: &str,
        thread: &str,
        status: Option<&str>,
        profile: Option<&str>,
    ) -> CoreResult<TypingEntry> {
        let v: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/typing"),
                &json!({ "thread": thread, "status": status, "profile": profile }),
            )
            .await?;
        serde_json::from_value(v["typing"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn upload_attachment(
        &self,
        board: &str,
        data: Vec<u8>,
        name: &str,
        mime: &str,
        profile: Option<&str>,
    ) -> CoreResult<FoldedAttachment> {
        let mut req = self
            .http
            .post(self.url(&format!("/api/v1/boards/{board}/attachments")))
            .header("x-atlify-board-token", &self.auth_token)
            .header("x-file-name", name)
            .header("content-type", mime);
        if let Some(p) = profile {
            req = req.header("x-atlify-board-profile", p);
        }
        let resp = req
            .body(data)
            .send()
            .await
            .map_err(|e| CoreError::Internal(format!("upload failed: {e}")))?;
        let v: Value = Self::parse_json(resp).await?;
        serde_json::from_value(v["attachment"].clone())
            .map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn download_attachment(&self, board: &str, id: &str) -> CoreResult<Vec<u8>> {
        let resp = self
            .http
            .get(self.url(&format!("/api/v1/boards/{board}/attachments/{id}")))
            .header("x-atlify-board-token", &self.auth_token)
            .send()
            .await
            .map_err(|e| CoreError::Internal(format!("download failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(CoreError::NotFound(format!(
                "attachment {id} download HTTP {}",
                resp.status()
            )));
        }
        resp.bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn list_tasks(
        &self,
        board: &str,
        channel: Option<&str>,
        state: Option<&str>,
    ) -> CoreResult<Vec<FoldedMessage>> {
        let mut qs = Vec::new();
        if let Some(c) = channel {
            qs.push(format!("channel={c}"));
        }
        if let Some(s) = state {
            qs.push(format!("state={s}"));
        }
        let suffix = if qs.is_empty() {
            String::new()
        } else {
            format!("?{}", qs.join("&"))
        };
        let v: Value = self
            .get_json(&format!("/api/v1/boards/{board}/tasks{suffix}"))
            .await?;
        serde_json::from_value(v["tasks"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn create_task(
        &self,
        board: &str,
        input: &TaskCreateInput,
    ) -> CoreResult<FoldedMessage> {
        let v: Value = self
            .post_json(&format!("/api/v1/boards/{board}/tasks"), &json!(input))
            .await?;
        serde_json::from_value(v["task"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn claim_task(
        &self,
        board: &str,
        id: &str,
        lease_s: Option<u64>,
        profile: Option<&str>,
    ) -> CoreResult<TaskClaimResult> {
        let id = id.trim_start_matches('#');
        self.post_json(
            &format!("/api/v1/boards/{board}/tasks/{id}/claim"),
            &json!({ "lease_s": lease_s, "profile": profile }),
        )
        .await
    }

    pub async fn complete_task(
        &self,
        board: &str,
        id: &str,
        result: Option<&str>,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let id = id.trim_start_matches('#');
        let v: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/tasks/{id}/complete"),
                &json!({ "result": result, "profile": profile }),
            )
            .await?;
        serde_json::from_value(v["task"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn release_task(
        &self,
        board: &str,
        id: &str,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let id = id.trim_start_matches('#');
        let v: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/tasks/{id}/release"),
                &json!({ "profile": profile }),
            )
            .await?;
        serde_json::from_value(v["task"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn fail_task(
        &self,
        board: &str,
        id: &str,
        reason: &str,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let id = id.trim_start_matches('#');
        let v: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/tasks/{id}/fail"),
                &json!({ "reason": reason, "profile": profile }),
            )
            .await?;
        serde_json::from_value(v["task"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn block_task(
        &self,
        board: &str,
        id: &str,
        reason: &str,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let id = id.trim_start_matches('#');
        let v: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/tasks/{id}/block"),
                &json!({ "reason": reason, "profile": profile }),
            )
            .await?;
        serde_json::from_value(v["task"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn unblock_task(
        &self,
        board: &str,
        id: &str,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let id = id.trim_start_matches('#');
        let v: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/tasks/{id}/unblock"),
                &json!({ "profile": profile }),
            )
            .await?;
        serde_json::from_value(v["task"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn assign_task(
        &self,
        board: &str,
        id: &str,
        assigned_for: Option<&str>,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let id = id.trim_start_matches('#');
        let v: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/tasks/{id}/assign"),
                &json!({ "for": assigned_for, "profile": profile }),
            )
            .await?;
        serde_json::from_value(v["task"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn reopen_task(
        &self,
        board: &str,
        id: &str,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let id = id.trim_start_matches('#');
        let v: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/tasks/{id}/reopen"),
                &json!({ "profile": profile }),
            )
            .await?;
        serde_json::from_value(v["task"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn cancel_task(
        &self,
        board: &str,
        id: &str,
        reason: &str,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let id = id.trim_start_matches('#');
        let v: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/tasks/{id}/cancel"),
                &json!({ "reason": reason, "profile": profile }),
            )
            .await?;
        serde_json::from_value(v["task"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn follow(&self, board: &str, target: &str) -> CoreResult<Value> {
        self.post_json(
            &format!("/api/v1/boards/{board}/inbox/follow"),
            &json!({ "target": target }),
        )
        .await
    }

    pub async fn unfollow(&self, board: &str, target: &str) -> CoreResult<Value> {
        self.post_json(
            &format!("/api/v1/boards/{board}/inbox/unfollow"),
            &json!({ "target": target }),
        )
        .await
    }

    pub async fn mark_inbox(&self, board: &str, thread_id: &str, read: bool) -> CoreResult<Value> {
        self.post_json(
            &format!("/api/v1/boards/{board}/inbox/mark"),
            &json!({ "thread_id": thread_id, "read": read }),
        )
        .await
    }

    pub async fn create_grant(
        &self,
        board: &str,
        principals: Vec<Value>,
        can: BTreeMap<String, Value>,
        profile: Option<&str>,
    ) -> CoreResult<atlify_board_protocol::StoredGrantRule> {
        let v: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/grants"),
                &json!({ "principals": principals, "can": can, "profile": profile }),
            )
            .await?;
        serde_json::from_value(v["grant"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn revoke_grant(
        &self,
        board: &str,
        grant_id: &str,
        profile: Option<&str>,
    ) -> CoreResult<()> {
        let suffix = profile.map(|p| format!("?profile={p}")).unwrap_or_default();
        let _: Value = self
            .delete_json(&format!("/api/v1/boards/{board}/grants/{grant_id}{suffix}"))
            .await?;
        Ok(())
    }

    pub async fn revoke_member(&self, board: &str, pubkey: &str) -> CoreResult<u32> {
        let v: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/revoke"),
                &json!({ "pubkey": pubkey }),
            )
            .await?;
        Ok(v["new_epoch"].as_u64().unwrap_or(1) as u32)
    }

    pub async fn issue_delegation(
        &self,
        profile: &str,
        can: BTreeMap<String, Vec<String>>,
        board_id: Option<&str>,
        expires_in_s: Option<u64>,
    ) -> CoreResult<String> {
        let v: Value = self
            .post_json(
                "/api/v1/identity/delegate",
                &json!({
                    "profile": profile,
                    "kind": "agent",
                    "board_id": board_id,
                    "can": can,
                    "expires_in_s": expires_in_s,
                }),
            )
            .await?;
        Ok(v["token"].as_str().unwrap_or("").to_string())
    }

    pub async fn list_agent_policies(&self, board: &str) -> CoreResult<Vec<crate::AgentPolicy>> {
        let v: Value = self
            .get_json(&format!("/api/v1/boards/{board}/agents"))
            .await?;
        serde_json::from_value(v["agents"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn set_agent_policy(
        &self,
        board: &str,
        profile: &str,
        role: Option<&str>,
        can: Option<BTreeMap<String, Vec<String>>>,
        paused: bool,
        expires_in_s: Option<u64>,
    ) -> CoreResult<crate::AgentPolicy> {
        let v: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/agents"),
                &json!({
                    "profile": profile,
                    "role": role,
                    "can": can,
                    "paused": paused,
                    "expires_in_s": expires_in_s,
                }),
            )
            .await?;
        serde_json::from_value(v["agent"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn remove_agent_policy(&self, board: &str, profile: &str) -> CoreResult<()> {
        let _: Value = self
            .post_json(
                &format!("/api/v1/boards/{board}/agents/remove"),
                &json!({ "profile": profile }),
            )
            .await?;
        Ok(())
    }

    pub async fn list_dms(&self) -> CoreResult<Vec<crate::DirectMessageSummary>> {
        let v: Value = self.get_json("/api/v1/dms").await?;
        serde_json::from_value(v["dms"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn open_peer_dm(&self, pubkey: &str, handle: Option<&str>) -> CoreResult<BoardInfo> {
        let v: Value = self
            .post_json(
                "/api/v1/dms/peer",
                &json!({ "pubkey": pubkey, "handle": handle }),
            )
            .await?;
        serde_json::from_value(v["board"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn open_agent_dm(&self, profile: &str) -> CoreResult<BoardInfo> {
        let v: Value = self
            .post_json("/api/v1/dms/agent", &json!({ "profile": profile }))
            .await?;
        serde_json::from_value(v["board"].clone()).map_err(|e| CoreError::Internal(e.to_string()))
    }

    pub async fn poll_events(
        &self,
        board: &str,
        after_seq: i64,
        limit: usize,
    ) -> CoreResult<(Vec<FoldedFeedEvent>, i64)> {
        let v: Value = self
            .get_json(&format!(
                "/api/v1/boards/{board}/events?after={after_seq}&limit={limit}"
            ))
            .await?;
        let events: Vec<FoldedFeedEvent> = serde_json::from_value(v["events"].clone())
            .map_err(|e| CoreError::Internal(e.to_string()))?;
        let cursor = v["cursor"].as_i64().unwrap_or(after_seq);
        Ok((events, cursor))
    }

    pub async fn open_event_stream(&self, board: Option<&str>) -> CoreResult<reqwest::Response> {
        let path = match board {
            Some(b) => format!("/api/v1/boards/{b}/stream"),
            None => "/api/v1/stream".to_string(),
        };
        let resp = self
            .stream_http
            .get(self.url(&path))
            .header("x-atlify-board-token", &self.auth_token)
            .header("accept", "text/event-stream")
            .send()
            .await
            .map_err(|e| CoreError::Internal(format!("sse connect {path}: {e}")))?;
        if !resp.status().is_success() {
            return Err(match resp.status().as_u16() {
                404 => CoreError::NotFound(format!("SSE endpoint {path} not found")),
                401 | 403 => CoreError::Forbidden("unauthorized SSE stream".into()),
                s => CoreError::Internal(format!("SSE stream HTTP {s}")),
            });
        }
        Ok(resp)
    }
}
