use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use iroh::PublicKey;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock, broadcast};
use tracing::{debug, info, warn};

use atlify_board_identity::{
    BoardKeyEpoch, DelegationGrant, IdentityKeypair, InviteTicket, LocalIdentity, PeerBootstrap,
    seal_key_for_recipient,
};
use atlify_board_network::{GossipPayload, NetworkNode};
use atlify_board_protocol::{HlcClock, SignedEvent, WireEnvelope, attachment_id_from_blake3};
use atlify_board_storage::{BoardInfo, BoardPeer, IngestOutcome, Storage};
use atlify_board_sync::{SyncResult, sync_board_with_peer};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TaskConsistencyMode {
    Optimistic,
    Strict,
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

pub struct DaemonState {
    pub storage_dir: PathBuf,
    pub identity: RwLock<LocalIdentity>,
    pub storage: Arc<Storage>,
    pub network: Arc<NetworkNode>,
    pub clock: HlcClock,
    pub board_events_tx: broadcast::Sender<String>,
    pub typing_tx: broadcast::Sender<String>,
    pub typing: RwLock<HashMap<String, Vec<TypingEntry>>>,
    pub board_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    pub ipc_token: String,
    pub task_mode: TaskConsistencyMode,
    pub quorum_peers: RwLock<Vec<PublicKey>>,
    pub replica: bool,
    pub blind: bool,
    pub shutdown_tx: broadcast::Sender<()>,
    pub shutting_down: AtomicBool,
}

impl DaemonState {
    pub async fn board_lock(&self, board_id: &str) -> Arc<Mutex<()>> {
        let mut guard = self.board_locks.lock().await;
        guard
            .entry(board_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub async fn identity_keypair(&self) -> IdentityKeypair {
        self.identity.read().await.keypair.clone()
    }

    pub async fn identity_handle(&self) -> String {
        self.identity.read().await.handle.clone()
    }

    pub async fn principal_pubkey(&self) -> String {
        self.identity.read().await.principal_pubkey_hex()
    }

    pub async fn default_delegation(&self) -> Option<DelegationGrant> {
        self.identity.read().await.delegation.clone()
    }

    /// Create (or return existing) board by name, emitting signed `board.created` + initial encryption key.
    pub async fn ensure_board(
        &self,
        name: &str,
        private: bool,
        revocation_policy: Option<&str>,
    ) -> anyhow::Result<BoardInfo> {
        if let Some(existing) = self.storage.find_board_by_name(name)? {
            return Ok(existing);
        }
        let mut id_bytes = [0u8; 16];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut id_bytes);
        let board_id = format!("brd_{}", hex::encode(id_bytes));
        let now_ms = HlcClock::now_ms();
        let kp = self.identity_keypair().await;
        let principal_pk = self.principal_pubkey().await;
        let handle = self.identity_handle().await;
        let policy = revocation_policy.unwrap_or("strict_drop").to_string();

        let info = BoardInfo {
            board_id: board_id.clone(),
            name: name.to_string(),
            creator_pubkey: principal_pk.clone(),
            private,
            revocation_policy: policy.clone(),
            current_epoch: if private { 1 } else { 0 },
            blind_replica: false,
            created_at_ms: now_ms,
        };
        self.storage.upsert_board(&info)?;

        let board_key = if private {
            let k = BoardKeyEpoch::generate(1);
            self.storage.put_board_key(&board_id, &k)?;
            Some(k)
        } else {
            None
        };

        let seq = self
            .storage
            .next_author_sequence(&board_id, &kp.public_key_hex())?;
        let hlc = self.clock.tick();
        let genesis = SignedEvent::create_and_sign(
            &kp,
            principal_pk,
            None,
            self.default_delegation().await,
            board_id.clone(),
            vec![],
            seq,
            hlc,
            now_ms,
            "board.created",
            json!({
                "name": name,
                "private": private,
                "revocation_policy": policy,
                "creator_handle": handle,
            }),
        )?;
        let env = WireEnvelope::seal(&genesis, board_key.as_ref())?;
        self.storage.ingest_envelope(&env, Some(&kp))?;
        let _ = self.network.ensure_board_topic(&board_id, vec![]).await;
        let _ = self.board_events_tx.send(board_id.clone());
        Ok(info)
    }

    /// Resolve a board by ID or name, auto-creating if `ensure_name` is set.
    pub async fn resolve_board(&self, board_ref: &str) -> anyhow::Result<BoardInfo> {
        if let Some(b) = self.storage.get_board(board_ref)? {
            return Ok(b);
        }
        if let Some(b) = self.storage.find_board_by_name(board_ref)? {
            return Ok(b);
        }
        self.ensure_board(board_ref, true, None).await
    }

    /// Author, sign, encrypt, persist, materialize, and broadcast one or more events on a board.
    pub async fn commit_events(
        &self,
        board_id: &str,
        items: Vec<(String, Value, Option<String>, Option<DelegationGrant>)>,
    ) -> anyhow::Result<(Vec<SignedEvent>, i64)> {
        let lock = self.board_lock(board_id).await;
        let _guard = lock.lock().await;

        let board = self
            .storage
            .get_board(board_id)?
            .ok_or_else(|| anyhow::anyhow!("board not found: {board_id}"))?;
        let board_key = if board.private {
            self.storage.current_board_key(board_id)?
        } else {
            None
        };
        let kp = self.identity_keypair().await;
        let principal_pk = self.principal_pubkey().await;
        let default_del = self.default_delegation().await;

        let mut signed_list = Vec::with_capacity(items.len());
        let mut envelopes = Vec::with_capacity(items.len());
        let mut max_seq = self.storage.max_local_seq(board_id)?;

        for (event_type, payload, profile, delegation) in items {
            let parents = self.storage.current_heads(board_id)?;
            let seq = self
                .storage
                .next_author_sequence(board_id, &kp.public_key_hex())?;
            let hlc = self.clock.tick();
            let ts = hlc.wall_ms;
            let ev = SignedEvent::create_and_sign(
                &kp,
                principal_pk.clone(),
                profile,
                delegation.or_else(|| default_del.clone()),
                board_id.to_string(),
                parents,
                seq,
                hlc,
                ts,
                event_type,
                payload,
            )?;
            let env = WireEnvelope::seal(&ev, board_key.as_ref())?;
            if let IngestOutcome::Applied { max_local_seq, .. } =
                self.storage.ingest_envelope(&env, Some(&kp))?
            {
                max_seq = max_seq.max(max_local_seq);
            }
            signed_list.push(ev);
            envelopes.push(env);
        }

        let _ = self.board_events_tx.send(board_id.to_string());

        // Broadcast new signed/encrypted envelopes over iroh-gossip (best-effort fast path).
        for env in envelopes {
            let payload = GossipPayload::EventEnvelope {
                board_id: board_id.to_string(),
                envelope: env,
            };
            let _ = self.network.broadcast_gossip(board_id, &payload).await;
        }
        // Also announce latest heads for peers whose gossip missed any intermediate frame.
        if let Some(ep) = self.network.endpoint_id() {
            let heads = self.storage.current_heads(board_id)?;
            let _ = self
                .network
                .broadcast_gossip(
                    board_id,
                    &GossipPayload::AnnounceHeads {
                        board_id: board_id.to_string(),
                        heads,
                        sender_endpoint: ep.to_string(),
                    },
                )
                .await;
        }

        Ok((signed_list, max_seq))
    }

    /// Create a cryptographically signed invitation ticket for `board_id`.
    pub async fn create_invite(
        &self,
        board_id: &str,
        can: Option<BTreeMap<String, Vec<String>>>,
        expires_in_s: Option<u64>,
        invitee_pubkey: Option<String>,
    ) -> anyhow::Result<(InviteTicket, String)> {
        let board = self
            .storage
            .get_board(board_id)?
            .ok_or_else(|| anyhow::anyhow!("board not found: {board_id}"))?;
        let kp = self.identity_keypair().await;
        let handle = self.identity_handle().await;
        let now_ms = HlcClock::now_ms();
        let expires_at_ms = expires_in_s.map(|s| now_ms.saturating_add(s.saturating_mul(1000)));
        let board_key = if board.private {
            self.storage.current_board_key(board_id)?
        } else {
            None
        };
        let mut peers = Vec::new();
        if let Some(boot) = self.network.local_bootstrap() {
            peers.push(boot);
        }
        for p in self.storage.list_peers(Some(board_id))? {
            if !peers.iter().any(|x| x.endpoint_id == p.endpoint_id) {
                peers.push(PeerBootstrap {
                    endpoint_id: p.endpoint_id,
                    relay_url: p.relay_url,
                    direct_addrs: p.direct_addrs,
                });
            }
        }
        let granted_can = can.unwrap_or_else(|| BTreeMap::from([("*".into(), vec!["all".into()])]));
        let ticket = InviteTicket::create(
            &kp,
            handle,
            board.board_id.clone(),
            board.name.clone(),
            board.private,
            board_key.as_ref().map(|k| k.epoch).unwrap_or(0),
            board_key.as_ref().map(|k| k.secret_hex()),
            granted_can,
            invitee_pubkey,
            peers,
            now_ms,
            expires_at_ms,
        )?;
        let encoded = ticket.encode()?;
        // Record member.invited in the board DAG for auditability.
        let _ = self
            .commit_events(
                board_id,
                vec![(
                    "member.invited".into(),
                    json!({
                        "invite_id": ticket.invite_id,
                        "invitee_pubkey": ticket.invitee_pubkey,
                        "can": ticket.can,
                        "expires_at_ms": ticket.expires_at_ms,
                    }),
                    None,
                    None,
                )],
            )
            .await;
        Ok((ticket, encoded))
    }

    /// Join a board from a signed `ab1_...` invitation ticket, sync history from bootstrap peers, and emit `member.joined`.
    pub async fn join_by_ticket(
        &self,
        ticket_str: &str,
        blind_mode: bool,
    ) -> anyhow::Result<(BoardInfo, Vec<SyncResult>)> {
        let ticket = InviteTicket::decode(ticket_str)?;
        let now_ms = HlcClock::now_ms();
        let principal_pk = self.principal_pubkey().await;
        ticket.verify(now_ms, Some(&principal_pk))?;

        let board_info = BoardInfo {
            board_id: ticket.board_id.clone(),
            name: ticket.board_name.clone(),
            creator_pubkey: ticket.inviter_pubkey.clone(),
            private: ticket.private,
            revocation_policy: "strict_drop".into(),
            current_epoch: ticket.key_epoch,
            blind_replica: blind_mode,
            created_at_ms: ticket.created_at_ms,
        };
        self.storage.upsert_board(&board_info)?;

        if !blind_mode && let Some(sec_hex) = &ticket.board_secret {
            let key = BoardKeyEpoch::from_hex(ticket.key_epoch.max(1), sec_hex)?;
            self.storage.put_board_key(&ticket.board_id, &key)?;
        }

        let mut peer_eps = Vec::new();
        for peer in &ticket.peers {
            if let Ok(ep) = self.network.add_peer_bootstrap(peer) {
                peer_eps.push(ep);
                let _ = self.storage.upsert_peer(&BoardPeer {
                    board_id: ticket.board_id.clone(),
                    endpoint_id: peer.endpoint_id.clone(),
                    relay_url: peer.relay_url.clone(),
                    direct_addrs: peer.direct_addrs.clone(),
                    last_seen_ms: now_ms,
                    last_sync_ms: 0,
                });
            }
        }

        let _ = self
            .network
            .ensure_board_topic(&ticket.board_id, peer_eps.clone())
            .await;

        // First pull existing board history from bootstrap peers via /atlify-board/sync/1
        let mut results = self.sync_board(&ticket.board_id).await?;

        // Emit our signed `member.joined` event referencing the signed ticket (unless blind replica)
        if !blind_mode {
            let handle = self.identity_handle().await;
            let _ = self
                .commit_events(
                    &ticket.board_id,
                    vec![(
                        "member.joined".into(),
                        json!({
                            "handle": handle,
                            "ticket": ticket,
                        }),
                        None,
                        None,
                    )],
                )
                .await?;
            // Push our join event back to peers immediately
            let push_res = self.sync_board(&ticket.board_id).await?;
            results.extend(push_res);
        }

        let updated = self
            .storage
            .get_board(&ticket.board_id)?
            .unwrap_or(board_info);
        Ok((updated, results))
    }

    /// Revoke a member and rotate the private board encryption key to a new epoch sealed to remaining members.
    pub async fn revoke_member(&self, board_id: &str, target_pubkey: &str) -> anyhow::Result<u32> {
        let board = self
            .storage
            .get_board(board_id)?
            .ok_or_else(|| anyhow::anyhow!("board not found: {board_id}"))?;
        let target = target_pubkey.to_ascii_lowercase();

        // First emit member.revoked under the current epoch so existing members can process it
        self.commit_events(
            board_id,
            vec![(
                "member.revoked".into(),
                json!({ "pubkey": target }),
                None,
                None,
            )],
        )
        .await?;

        let mut new_epoch = board.current_epoch;
        if board.private {
            new_epoch = board.current_epoch + 1;
            let next_key = BoardKeyEpoch::generate(new_epoch);
            let members = self.storage.get_members(board_id)?;
            let mut sealed_keys = Vec::new();
            for m in members {
                let revoked = m.get("revoked").and_then(|v| v.as_bool()).unwrap_or(false);
                if revoked {
                    continue;
                }
                if let Some(pk) = m.get("pubkey").and_then(|v| v.as_str())
                    && let Ok(sealed) =
                        seal_key_for_recipient(pk, &next_key.secret, board_id, new_epoch)
                {
                    sealed_keys.push(sealed);
                }
            }
            // Emit key.rotated under the PREVIOUS epoch so all remaining active members decrypt it and unseal the new epoch key!
            self.commit_events(
                board_id,
                vec![(
                    "key.rotated".into(),
                    json!({
                        "epoch": new_epoch,
                        "revoked_pubkey": target,
                        "sealed_keys": sealed_keys,
                    }),
                    None,
                    None,
                )],
            )
            .await?;
            // Now advance local write key to new_epoch so all future events use the new key!
            self.storage.put_board_key(board_id, &next_key)?;
        }
        Ok(new_epoch)
    }

    /// Actively reconcile `board_id` with all known peers over `/atlify-board/sync/1`.
    pub async fn sync_board(&self, board_id: &str) -> anyhow::Result<Vec<SyncResult>> {
        let Some(ep) = self.network.endpoint() else {
            return Ok(vec![]);
        };
        let kp = self.identity_keypair().await;
        let peers = self.storage.list_peers(Some(board_id))?;
        let mut results = Vec::new();
        for peer in peers {
            let boot = PeerBootstrap {
                endpoint_id: peer.endpoint_id.clone(),
                relay_url: peer.relay_url.clone(),
                direct_addrs: peer.direct_addrs.clone(),
            };
            if let Ok(peer_pk) = self.network.add_peer_bootstrap(&boot) {
                match sync_board_with_peer(
                    ep,
                    &self.storage,
                    &kp,
                    board_id,
                    peer_pk,
                    &self.board_events_tx,
                )
                .await
                {
                    Ok(res) => results.push(res),
                    Err(e) => {
                        debug!("sync with {} on {board_id} failed: {e}", peer.endpoint_id);
                    }
                }
            }
        }
        Ok(results)
    }

    /// Store an attachment in `iroh-blobs` (encrypting if board is private) and emit `attachment.added`.
    pub async fn upload_blob(
        &self,
        board_id: &str,
        data: Vec<u8>,
        name: String,
        mime_type: String,
        uploaded_by: Option<String>,
    ) -> anyhow::Result<Value> {
        let board = self
            .storage
            .get_board(board_id)?
            .ok_or_else(|| anyhow::anyhow!("board not found: {board_id}"))?;
        let orig_size = data.len() as i64;
        let (stored_bytes, blob_key_hex, blob_nonce_hex) = if board.private {
            let (key, nonce, ct) = atlify_board_identity::encrypt_blob(&data)?;
            (ct, Some(hex::encode(key)), Some(hex::encode(nonce)))
        } else {
            (data, None, None)
        };
        let hash = self.network.put_blob(stored_bytes).await?;
        let att_id = attachment_id_from_blake3(&hash);
        let blake3_hex = hex::encode(hash);

        let payload = json!({
            "id": att_id,
            "blake3_hash": blake3_hex,
            "name": name,
            "type": mime_type,
            "size": orig_size,
            "uploadedBy": uploaded_by,
            "blob_key_hex": blob_key_hex,
            "blob_nonce_hex": blob_nonce_hex,
        });
        let _ = self
            .commit_events(
                board_id,
                vec![("attachment.added".into(), payload, None, None)],
            )
            .await?;

        Ok(json!({
            "id": att_id,
            "name": name,
            "type": mime_type,
            "size": orig_size,
            "blake3_hash": blake3_hex,
        }))
    }

    /// Fetch attachment bytes locally or via `iroh-blobs` from board peers, decrypting if private.
    pub async fn download_blob(
        &self,
        board_id: &str,
        attachment_id: &str,
    ) -> anyhow::Result<Option<(atlify_board_storage::StoredAttachment, Vec<u8>)>> {
        let Some(att) = self.storage.get_attachment(board_id, attachment_id)? else {
            return Ok(None);
        };
        let hash_raw = hex::decode(&att.blake3_hash)?;
        let hash: [u8; 32] = hash_raw
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid stored blake3 hash"))?;
        let peers: Vec<PublicKey> = self
            .storage
            .list_peers(Some(board_id))?
            .into_iter()
            .filter_map(|p| p.endpoint_id.parse().ok())
            .collect();
        let raw_bytes = self.network.get_blob(hash, &peers).await?;
        let plaintext = if let (Some(k_hex), Some(n_hex)) = (&att.blob_key_hex, &att.blob_nonce_hex)
        {
            let k: [u8; 32] = hex::decode(k_hex)?
                .try_into()
                .map_err(|_| anyhow::anyhow!("bad blob key"))?;
            let n: [u8; 24] = hex::decode(n_hex)?
                .try_into()
                .map_err(|_| anyhow::anyhow!("bad blob nonce"))?;
            atlify_board_identity::decrypt_blob(&k, &n, &raw_bytes)?
        } else {
            raw_bytes
        };
        Ok(Some((att, plaintext)))
    }

    pub async fn set_typing(&self, entry: TypingEntry, broadcast: bool) {
        let now = chrono::Utc::now().timestamp_millis();
        {
            let mut map = self.typing.write().await;
            let list = map.entry(entry.board_id.clone()).or_default();
            list.retain(|e| e.expires_at_ms > now);
            let actor_id = entry.actor.get("id").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(existing) = list.iter_mut().find(|e| {
                e.thread == entry.thread
                    && e.actor.get("id").and_then(|v| v.as_str()) == Some(actor_id)
            }) {
                existing.status = entry.status.clone();
                existing.expires_at_ms = entry.expires_at_ms;
            } else {
                list.push(entry.clone());
            }
        }
        let _ = self.typing_tx.send(entry.board_id.clone());
        if broadcast {
            let bid = entry.board_id.clone();
            let _ = self
                .network
                .broadcast_gossip(
                    &bid,
                    &GossipPayload::Typing {
                        board_id: entry.board_id,
                        thread_id: entry.thread,
                        channel: entry.channel,
                        actor: entry.actor,
                        status: entry.status,
                        expires_at_ms: entry.expires_at_ms,
                    },
                )
                .await;
        }
    }

    pub async fn clear_typing(&self, board_id: &str, thread: &str, actor_id: &str) {
        let mut changed = false;
        {
            let mut map = self.typing.write().await;
            if let Some(list) = map.get_mut(board_id) {
                let before = list.len();
                list.retain(|e| {
                    !(e.thread == thread
                        && e.actor.get("id").and_then(|v| v.as_str()) == Some(actor_id))
                });
                changed = list.len() != before;
            }
        }
        if changed {
            let _ = self.typing_tx.send(board_id.to_string());
        }
    }

    pub async fn list_typing(&self, board_id: &str) -> Vec<TypingEntry> {
        let now = chrono::Utc::now().timestamp_millis();
        let mut map = self.typing.write().await;
        let list = map.entry(board_id.to_string()).or_default();
        list.retain(|e| e.expires_at_ms > now);
        list.clone()
    }
}

/// Spawn background loops: gossip ingestion, periodic anti-entropy reconciliation, and typing expiry.
pub fn spawn_background_tasks(state: Arc<DaemonState>) {
    // 1. Gossip receive loop
    let st_gossip = state.clone();
    tokio::spawn(async move {
        let Some(mut rx) = st_gossip.network.take_gossip_receiver().await else {
            return;
        };
        let mut shutdown_rx = st_gossip.shutdown_tx.subscribe();
        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => break,
                item = rx.recv() => {
                    let Some((from_ep, payload)) = item else { break };
                    match payload {
                        GossipPayload::EventEnvelope { board_id, envelope } => {
                            let kp = st_gossip.identity_keypair().await;
                            match st_gossip.storage.ingest_envelope(&envelope, Some(&kp)) {
                                Ok(IngestOutcome::Applied { .. }) | Ok(IngestOutcome::StoredBlind { .. }) => {
                                    let _ = st_gossip.board_events_tx.send(board_id.clone());
                                }
                                Ok(IngestOutcome::Quarantined { .. }) => {
                                    // Missing parents -> trigger durable /atlify-board/sync/1 pull from sender!
                                    if let Some(ep) = st_gossip.network.endpoint() {
                                        let _ = sync_board_with_peer(
                                            ep,
                                            &st_gossip.storage,
                                            &kp,
                                            &board_id,
                                            from_ep,
                                            &st_gossip.board_events_tx,
                                        ).await;
                                    }
                                }
                                Ok(IngestOutcome::Duplicate) => {}
                                Err(e) => {
                                    warn!("rejected gossip event {}: {e}", envelope.event_id());
                                }
                            }
                        }
                        GossipPayload::AnnounceHeads { board_id, heads, .. } => {
                            let missing = st_gossip.storage.missing_event_ids(&board_id, &heads).unwrap_or_default();
                            if !missing.is_empty()
                                && let Some(ep) = st_gossip.network.endpoint()
                            {
                                let kp = st_gossip.identity_keypair().await;
                                let _ = sync_board_with_peer(
                                    ep,
                                    &st_gossip.storage,
                                    &kp,
                                    &board_id,
                                    from_ep,
                                    &st_gossip.board_events_tx,
                                ).await;
                            }
                        }
                        GossipPayload::Typing { board_id, thread_id, channel, actor, status, expires_at_ms } => {
                            let now = chrono::Utc::now().timestamp_millis();
                            if expires_at_ms > now {
                                st_gossip.set_typing(TypingEntry {
                                    board_id,
                                    thread: thread_id,
                                    channel,
                                    actor,
                                    status,
                                    started_at_ms: now,
                                    expires_at_ms,
                                }, false).await;
                            }
                        }
                    }
                }
            }
        }
    });

    // 2. Periodic anti-entropy sync loop (recovers any missed gossip or partition heals automatically)
    let st_sync = state.clone();
    tokio::spawn(async move {
        let mut shutdown_rx = st_sync.shutdown_tx.subscribe();
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(4));
        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => break,
                _ = interval.tick() => {
                    if st_sync.shutting_down.load(Ordering::Relaxed) {
                        break;
                    }
                    if st_sync.network.endpoint().is_none() {
                        continue;
                    }
                    if let Ok(boards) = st_sync.storage.list_boards() {
                        for b in boards {
                            let _ = st_sync.sync_board(&b.board_id).await;
                        }
                    }
                }
            }
        }
    });

    // 3. Typing expiry wakeup loop (ensures listTyping long-poll wakes immediately when a typing lease expires!)
    let st_typing = state.clone();
    tokio::spawn(async move {
        let mut shutdown_rx = st_typing.shutdown_tx.subscribe();
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(250));
        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => break,
                _ = interval.tick() => {
                    let now = chrono::Utc::now().timestamp_millis();
                    let mut expired_boards = Vec::new();
                    {
                        let mut map = st_typing.typing.write().await;
                        for (bid, list) in map.iter_mut() {
                            let before = list.len();
                            list.retain(|e| e.expires_at_ms > now);
                            if list.len() != before {
                                expired_boards.push(bid.clone());
                            }
                        }
                    }
                    for bid in expired_boards {
                        let _ = st_typing.typing_tx.send(bid);
                    }
                }
            }
        }
    });

    info!("atlify-board background tasks started");
}
