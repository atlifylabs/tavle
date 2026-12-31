use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use iroh::PublicKey;
use rand::RngCore;
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock, broadcast};
use tracing::{debug, info};

use atlify_board_identity::{
    BoardKeyEpoch, DelegationGrant, DelegationKind, IdentityKeypair, IdentityKind, InviteTicket,
    LocalIdentity, PeerBootstrap, keys::KeyRotationProof, load_or_create_identity,
    seal_key_for_recipient,
};
use atlify_board_network::{GossipPayload, NetworkConfig, NetworkNode};
use atlify_board_protocol::{
    HlcClock, SignedEvent, StoredGrantRule, WireEnvelope, attachment_id_from_blake3,
    check_event_authorization, message_id_from_event_id,
};
use atlify_board_storage::{
    BoardInfo, BoardPeer, IngestOutcome, LocalWatcherRecord, Storage, WatcherMatchRecord,
    fold::{FoldedActor, FoldedAttachment, FoldedChannel, FoldedFeedEvent, FoldedMessage},
};
use atlify_board_sync::{
    QuorumCommand, QuorumProtocolHandler, SyncProtocolHandler, SyncResult, offer_dm_to_peer,
    run_quorum_command, sync_board_with_peer,
};

use crate::error::{CoreError, CoreResult};
use crate::types::{
    AgentPolicy, BoardSnapshot, BoardUpdate, DirectMessageSummary, DoctorBoardStatus, DoctorReport,
    InboxItem, InboxState, NodeConfig, PostInput, ReplyInput, TaskClaimResult, TaskConsistencyMode,
    TaskCreateInput, ThreadDetail, ThreadSummary, TypingEntry, WhoAmI, classify_role_from_can,
    display_actor, effective_task_state, ms_to_iso, role_to_permissions, sha256_hex,
};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct StoredAgentDelegation {
    policy: AgentPolicy,
    grant: DelegationGrant,
    secret_key_hex: String,
}

fn agent_policy_meta_key(board_id: &str, profile: &str) -> String {
    format!(
        "agent_policy:{}:{}",
        board_id.trim(),
        profile.trim().to_ascii_lowercase()
    )
}

pub fn is_dm_board_id(board_id: &str) -> bool {
    board_id.starts_with("dm_")
}

pub fn dm_board_id_for_peers(pk_a: &str, pk_b: &str) -> String {
    let a = pk_a.trim().to_ascii_lowercase();
    let b = pk_b.trim().to_ascii_lowercase();
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    let hex = sha256_hex(format!("atlify-board:dm:v1\0{lo}\0{hi}").as_bytes());
    format!("dm_{}", &hex[..32])
}

pub fn dm_board_id_for_agent(owner_pk: &str, agent_profile: &str) -> String {
    let owner = owner_pk.trim().to_ascii_lowercase();
    let prof = agent_profile.trim().to_ascii_lowercase();
    let hex = sha256_hex(format!("atlify-board:dm-agent:v1\0{owner}\0{prof}").as_bytes());
    format!("dm_{}", &hex[..32])
}

pub struct BoardEngine {
    pub storage_dir: PathBuf,
    pub identity: RwLock<LocalIdentity>,
    pub storage: Arc<Storage>,
    pub network: Arc<NetworkNode>,
    pub clock: HlcClock,
    pub updates_tx: broadcast::Sender<BoardUpdate>,
    pub board_events_tx: broadcast::Sender<String>,
    pub typing: RwLock<HashMap<String, Vec<TypingEntry>>>,
    board_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    pub task_mode: TaskConsistencyMode,
    pub quorum_peers: RwLock<Vec<PublicKey>>,
    pub replica: bool,
    pub blind: bool,
    pub shutdown_tx: broadcast::Sender<()>,
    shutting_down: AtomicBool,
}

impl BoardEngine {
    /// Open or initialize a complete decentralized atlify-board node in-process.
    pub async fn open(config: NodeConfig) -> CoreResult<Arc<Self>> {
        std::fs::create_dir_all(&config.storage_dir)
            .map_err(|e| CoreError::Internal(format!("create storage dir: {e}")))?;

        let identity_dir = config
            .identity_path
            .clone()
            .unwrap_or_else(|| config.storage_dir.join("identity"));
        let default_handle = config.handle.clone().unwrap_or_else(|| {
            std::env::var("USER")
                .or_else(|_| std::env::var("USERNAME"))
                .unwrap_or_else(|_| "user".into())
        });
        let kind = if config.replica {
            IdentityKind::Device
        } else {
            IdentityKind::Human
        };
        let identity = load_or_create_identity(&identity_dir, &default_handle, kind, None)?;
        let iroh_secret = identity.iroh_secret_key();
        let node_id = identity.keypair.public_key_hex();

        let db_path = config.storage_dir.join("atlify-board.db");
        let storage = Arc::new(Storage::open(&db_path)?);
        let blobs_dir = config.storage_dir.join("blobs");

        let (board_events_tx, _) = broadcast::channel::<String>(256);
        let (updates_tx, _) = broadcast::channel::<BoardUpdate>(256);
        let (shutdown_tx, _) = broadcast::channel::<()>(16);

        let sync_handler = SyncProtocolHandler {
            storage: storage.clone(),
            identity: Arc::new(identity.keypair.clone()),
            board_events_tx: board_events_tx.clone(),
        };
        let quorum_handler = QuorumProtocolHandler {
            storage: storage.clone(),
        };

        let net_cfg = NetworkConfig {
            enabled: config.network_enabled,
            blobs_dir,
            relay_mode: config.relay.clone(),
            discovery: config.discovery.clone(),
            bind_port: config.bind_port,
        };
        let network = NetworkNode::start(
            net_cfg,
            iroh_secret,
            Some(sync_handler),
            Some(quorum_handler),
        )
        .await?;

        let mut parsed_quorum = Vec::new();
        for raw in &config.quorum_peers {
            if let Ok(pk) = raw.parse::<PublicKey>() {
                parsed_quorum.push(pk);
            }
        }

        let engine = Arc::new(Self {
            storage_dir: config.storage_dir.clone(),
            identity: RwLock::new(identity),
            storage,
            network,
            clock: HlcClock::new(node_id),
            updates_tx,
            board_events_tx,
            typing: RwLock::new(HashMap::new()),
            board_locks: Mutex::new(HashMap::new()),
            task_mode: config.task_mode,
            quorum_peers: RwLock::new(parsed_quorum),
            replica: config.replica,
            blind: config.blind,
            shutdown_tx,
            shutting_down: AtomicBool::new(false),
        });

        // Re-join gossip topics & peer routing info for existing boards on startup.
        for b in engine.storage.list_boards()? {
            let mut eps = Vec::new();
            for p in engine.storage.list_peers(Some(&b.board_id))? {
                let boot = PeerBootstrap {
                    endpoint_id: p.endpoint_id.clone(),
                    relay_url: p.relay_url.clone(),
                    direct_addrs: p.direct_addrs.clone(),
                };
                if let Ok(ep) = engine.network.add_peer_bootstrap(&boot) {
                    eps.push(ep);
                }
            }
            let _ = engine.network.ensure_board_topic(&b.board_id, eps).await;
        }

        if let Some(board_name) = &config.default_board
            && !config.blind
            && engine.storage.list_boards()?.is_empty()
        {
            let _ = engine
                .ensure_board(board_name, config.private_default, None)
                .await?;
        }

        // Forward low-level board_events_tx (from SyncProtocolHandler) into typed updates_tx.
        {
            let eng = engine.clone();
            let mut rx = engine.board_events_tx.subscribe();
            let mut sd = engine.shutdown_tx.subscribe();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = sd.recv() => break,
                        res = rx.recv() => {
                            if let Ok(bid) = res {
                                let seq = eng.storage.max_local_seq(&bid).unwrap_or(0);
                                let _ = eng.updates_tx.send(BoardUpdate {
                                    board_id: bid,
                                    kind: "sync".into(),
                                    max_local_seq: seq,
                                });
                            }
                        }
                    }
                }
            });
        }

        // Start background gossip consumer + periodic anti-entropy + due schedule runner.
        engine.spawn_background_tasks();

        info!(
            storage = %engine.storage_dir.display(),
            endpoint = ?engine.network.endpoint_id().map(|e| e.to_string()),
            "atlify-board pure-Rust engine ready"
        );
        Ok(engine)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<BoardUpdate> {
        self.updates_tx.subscribe()
    }

    fn emit_update(&self, board_id: &str, kind: &str, max_local_seq: i64) {
        let _ = self.updates_tx.send(BoardUpdate {
            board_id: board_id.to_string(),
            kind: kind.to_string(),
            max_local_seq,
        });
    }

    fn spawn_background_tasks(self: &Arc<Self>) {
        // 1. Gossip incoming envelope/head/typing processor
        {
            let eng = self.clone();
            let mut sd = self.shutdown_tx.subscribe();
            tokio::spawn(async move {
                let Some(mut rx) = eng.network.take_gossip_receiver().await else {
                    return;
                };
                loop {
                    tokio::select! {
                        _ = sd.recv() => break,
                        msg = rx.recv() => {
                            let Some((_from_ep, payload)) = msg else { break };
                            let board_id = match &payload {
                                GossipPayload::EventEnvelope { board_id, .. }
                                | GossipPayload::AnnounceHeads { board_id, .. }
                                | GossipPayload::Typing { board_id, .. } => board_id.clone(),
                            };
                            eng.handle_gossip_message(&board_id, payload).await;
                        }
                    }
                }
            });
        }

        // 2. Periodic anti-entropy sync every 5 seconds + typing cleanup
        {
            let eng = self.clone();
            let mut sd = self.shutdown_tx.subscribe();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(5));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        _ = sd.recv() => break,
                        _ = tick.tick() => {
                            eng.prune_expired_typing().await;
                            if eng.network.endpoint().is_some()
                                && let Ok(boards) = eng.storage.list_boards()
                            {
                                for b in boards {
                                    let _ = eng.sync_board(&b.board_id).await;
                                }
                            }
                        }
                    }
                }
            });
        }

        // 3. Schedule runner every 2 seconds
        {
            let eng = self.clone();
            let mut sd = self.shutdown_tx.subscribe();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(2));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        _ = sd.recv() => break,
                        _ = tick.tick() => {
                            if !eng.blind {
                                eng.fire_due_schedules().await;
                            }
                        }
                    }
                }
            });
        }

        // 4. Direct QUIC sync & incoming E2EE DM auto-join listener
        {
            let eng = self.clone();
            let mut rx = self.board_events_tx.subscribe();
            let mut sd = self.shutdown_tx.subscribe();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = sd.recv() => break,
                        res = rx.recv() => {
                            let Ok(board_id) = res else { break };
                            eng.handle_board_sync_notification(&board_id).await;
                        }
                    }
                }
            });
        }
    }

    async fn handle_board_sync_notification(&self, board_id: &str) {
        if is_dm_board_id(board_id) {
            // Ensure we subscribe ONLY to this DM's 2-party peer topic (never broadcast to other boards)
            if let Ok(peers) = self.storage.list_peers(Some(board_id)) {
                let mut eps = Vec::new();
                for p in peers {
                    let boot = PeerBootstrap {
                        endpoint_id: p.endpoint_id,
                        relay_url: p.relay_url,
                        direct_addrs: p.direct_addrs,
                    };
                    if let Ok(ep) = self.network.add_peer_bootstrap(&boot) {
                        eps.push(ep);
                    }
                }
                let _ = self.network.ensure_board_topic(board_id, eps).await;
            }

            // If this DM just arrived via OfferDm, commit our own signed `member.joined` & sync back!
            let pending_key = format!("dm_pending_join:{board_id}");
            if let Ok(Some(ticket_str)) = self.storage.get_meta(&pending_key)
                && !ticket_str.trim().is_empty()
            {
                let _ = self.storage.set_meta(&pending_key, "");
                if let Ok(ticket) = InviteTicket::decode(ticket_str.trim())
                    && !self.blind
                {
                    let handle = self.identity_handle().await;
                    let (_, _, _, seen) = self.build_actor_payload(None).await;
                    let _ = self
                        .commit_events(
                            board_id,
                            vec![
                                (
                                    "member.joined".into(),
                                    json!({ "handle": handle, "ticket": ticket }),
                                    None,
                                    None,
                                ),
                                ("actor.seen".into(), seen, None, None),
                            ],
                        )
                        .await;
                    let _ = self.sync_board(board_id).await;
                }
            }
        }
        let seq = self.storage.max_local_seq(board_id).unwrap_or(0);
        self.emit_update(board_id, "sync", seq);
        if is_dm_board_id(board_id) {
            self.emit_update("__dm__", "dm", seq);
        }
    }

    async fn handle_gossip_message(&self, board_id: &str, payload: GossipPayload) {
        match payload {
            GossipPayload::EventEnvelope { envelope, .. } => {
                let kp = self.identity_keypair().await;
                match self.storage.ingest_envelope(&envelope, Some(&kp)) {
                    Ok(IngestOutcome::Applied { max_local_seq, .. }) => {
                        self.emit_update(board_id, "event", max_local_seq);
                    }
                    Ok(IngestOutcome::StoredBlind { local_seq, .. }) => {
                        self.emit_update(board_id, "blind_event", local_seq);
                    }
                    Ok(IngestOutcome::Quarantined { .. }) => {
                        // Missing parents detected -> pull immediately over /atlify-board/sync/1
                        let _ = self.sync_board(board_id).await;
                    }
                    Ok(IngestOutcome::Duplicate) => {}
                    Err(e) => debug!("dropped invalid gossip envelope on {board_id}: {e}"),
                }
            }
            GossipPayload::AnnounceHeads { heads, .. } => {
                if let Ok(local_heads) = self.storage.current_heads(board_id)
                    && heads.iter().any(|h| !local_heads.contains(h))
                {
                    let _ = self.sync_board(board_id).await;
                }
            }
            GossipPayload::Typing {
                thread_id,
                channel,
                actor,
                status,
                expires_at_ms,
                ..
            } => {
                let entry = TypingEntry {
                    board_id: board_id.to_string(),
                    thread: thread_id,
                    channel,
                    actor,
                    status,
                    started_at_ms: HlcClock::now_ms() as i64,
                    expires_at_ms,
                };
                self.record_typing_local(entry).await;
                let seq = self.storage.max_local_seq(board_id).unwrap_or(0);
                self.emit_update(board_id, "typing", seq);
            }
        }
    }

    pub async fn shutdown(&self) {
        if self.shutting_down.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.shutdown_tx.send(());
        self.network.shutdown().await;
    }

    async fn board_lock(&self, board_id: &str) -> Arc<Mutex<()>> {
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

    pub async fn principal_id(&self) -> String {
        format!("atlify-board:user:{}", self.principal_pubkey().await)
    }

    pub async fn default_delegation(&self) -> Option<DelegationGrant> {
        self.identity.read().await.delegation.clone()
    }

    pub async fn whoami(&self) -> WhoAmI {
        let id = self.identity.read().await;
        WhoAmI {
            handle: id.handle.clone(),
            principal: format!("atlify-board:user:{}", id.principal_pubkey_hex()),
            pubkey: id.keypair.public_key_hex(),
            kind: format!("{:?}", id.kind).to_lowercase(),
            endpoint_id: self.network.endpoint_id().map(|e| e.to_string()),
            bootstrap: self.network.local_bootstrap(),
            task_mode: self.task_mode,
            replica: self.replica,
            blind: self.blind,
        }
    }

    async fn build_actor_payload(&self, profile: Option<&str>) -> (String, String, Value, Value) {
        let handle = self.identity_handle().await;
        let principal = self.principal_id().await;
        let clean_profile = profile
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let (actor_id, actor_seen) = match &clean_profile {
            Some(prof) => {
                let id = format!("{principal}+{prof}");
                let seen = json!({
                    "actor": id,
                    "kind": "agent",
                    "handle": format!("{handle}/{prof}"),
                    "name": prof,
                    "via": {
                        "id": principal,
                        "handle": handle,
                        "name": handle,
                    },
                    "verified": true,
                });
                (id, seen)
            }
            None => {
                let seen = json!({
                    "actor": principal,
                    "kind": "person",
                    "handle": handle,
                    "name": handle,
                    "verified": true,
                });
                (principal.clone(), seen)
            }
        };
        let by = json!({
            "actor": actor_id,
            "principal": principal,
            "profile": clean_profile,
        });
        (actor_id, principal, by, actor_seen)
    }

    /// Create (or return existing) board by name.
    pub async fn ensure_board(
        &self,
        name: &str,
        private: bool,
        revocation_policy: Option<&str>,
    ) -> CoreResult<BoardInfo> {
        if let Some(existing) = self.storage.find_board_by_name(name)? {
            return Ok(existing);
        }
        let mut id_bytes = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut id_bytes);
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
            principal_pk.clone(),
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

        // Record creator actor immediately
        let (_, _, _, seen) = self.build_actor_payload(None).await;
        let _ = self
            .commit_events(&board_id, vec![("actor.seen".into(), seen, None, None)])
            .await;

        let _ = self.network.ensure_board_topic(&board_id, vec![]).await;
        let max_seq = self.storage.max_local_seq(&board_id)?;
        self.emit_update(&board_id, "board.created", max_seq);
        Ok(info)
    }

    pub async fn resolve_board(&self, board_ref: &str) -> CoreResult<BoardInfo> {
        if !board_ref.is_empty() {
            if let Some(b) = self.storage.get_board(board_ref)? {
                return Ok(b);
            }
            if let Some(b) = self.storage.find_board_by_name(board_ref)? {
                return Ok(b);
            }
        }
        if board_ref.is_empty()
            && let Some(first) = self
                .storage
                .list_boards()?
                .into_iter()
                .find(|b| !is_dm_board_id(&b.board_id))
        {
            return Ok(first);
        }
        let target = if board_ref.is_empty() {
            "default"
        } else {
            board_ref
        };
        self.ensure_board(target, true, None).await
    }

    pub fn list_boards(&self) -> CoreResult<Vec<BoardInfo>> {
        Ok(self.storage.list_boards()?)
    }

    /// Open (or create) a true end-to-end encrypted 1-on-1 Direct Message board with `target_pubkey`.
    ///
    /// Security guarantees:
    /// - Fresh per-DM 256-bit AES-256-GCM key epoch, never shared with workspace boards.
    /// - Key is X25519-sealed exclusively to `target_pubkey` (`seal_key_for_recipient`) and delivered
    ///   directly over 1-to-1 authenticated QUIC (`OfferDm`), NEVER broadcast to unrelated peers.
    /// - Gossip topic `topic_id_for_board(dm_id)` bootstraps ONLY the 1 DM recipient peer.
    pub async fn open_peer_dm(
        &self,
        target_pubkey: &str,
        target_handle: Option<&str>,
    ) -> CoreResult<BoardInfo> {
        let target_pk = target_pubkey.trim().to_ascii_lowercase();
        if target_pk.is_empty() {
            return Err(CoreError::BadRequest("target_pubkey is required".into()));
        }
        let my_pk = self.principal_pubkey().await.to_ascii_lowercase();
        if target_pk == my_pk {
            return Err(CoreError::BadRequest(
                "cannot open a peer DM with yourself".into(),
            ));
        }
        let my_handle = self.identity_handle().await;
        let other_handle = target_handle
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| target_pk.chars().take(12).collect());
        let dm_id = dm_board_id_for_peers(&my_pk, &target_pk);
        let now_ms = HlcClock::now_ms();
        let kp = self.identity_keypair().await;

        let created_now = self.storage.get_board(&dm_id)?.is_none();
        let info = if let Some(existing) = self.storage.get_board(&dm_id)? {
            existing
        } else {
            let (h1, h2) = if my_handle <= other_handle {
                (my_handle.as_str(), other_handle.as_str())
            } else {
                (other_handle.as_str(), my_handle.as_str())
            };
            let dm_name = format!("dm:{h1}:{h2}");
            let info = BoardInfo {
                board_id: dm_id.clone(),
                name: dm_name.clone(),
                creator_pubkey: my_pk.clone(),
                private: true,
                revocation_policy: "strict_drop".into(),
                current_epoch: 1,
                blind_replica: false,
                created_at_ms: now_ms,
            };
            self.storage.upsert_board(&info)?;
            let key = BoardKeyEpoch::generate(1);
            self.storage.put_board_key(&dm_id, &key)?;

            let seq = self
                .storage
                .next_author_sequence(&dm_id, &kp.public_key_hex())?;
            let hlc = self.clock.tick();
            let genesis = SignedEvent::create_and_sign(
                &kp,
                my_pk.clone(),
                None,
                self.default_delegation().await,
                dm_id.clone(),
                vec![],
                seq,
                hlc,
                now_ms,
                "board.created",
                json!({
                    "name": dm_name,
                    "private": true,
                    "revocation_policy": "strict_drop",
                    "creator_handle": my_handle,
                    "dm": true,
                    "participants": [my_pk, target_pk],
                }),
            )?;
            let env = WireEnvelope::seal(&genesis, Some(&key))?;
            self.storage.ingest_envelope(&env, Some(&kp))?;

            let (_, _, _, seen) = self.build_actor_payload(None).await;
            let _ = self
                .commit_events(
                    &dm_id,
                    vec![
                        ("actor.seen".into(), seen, None, None),
                        (
                            "channel.created".into(),
                            json!({ "channel": "dm" }),
                            None,
                            None,
                        ),
                    ],
                )
                .await?;
            info
        };

        // Persist human-readable peer DM metadata locally
        let _ = self.storage.set_meta(
            &format!("dm_meta:{dm_id}"),
            &json!({
                "kind": "peer",
                "target_id": target_pk,
                "label": other_handle,
            })
            .to_string(),
        );

        // Deliver X25519-sealed DM offer over direct 1-to-1 QUIC if target hasn't joined yet
        let target_already_member = self
            .storage
            .get_members(&dm_id)
            .unwrap_or_default()
            .iter()
            .any(|m| {
                m.get("pubkey")
                    .and_then(|v| v.as_str())
                    .is_some_and(|pk| pk.eq_ignore_ascii_case(&target_pk))
            });

        if (created_now || !target_already_member)
            && let Some(ep) = self.network.endpoint()
            && let Some(board_key) = self.storage.current_board_key(&dm_id)?
        {
            let sealed_key =
                seal_key_for_recipient(&target_pk, &board_key.secret, &dm_id, board_key.epoch)?;
            let mut local_peers = Vec::new();
            if let Some(boot) = self.network.local_bootstrap() {
                local_peers.push(boot);
            }
            let ticket = InviteTicket::create(
                &kp,
                my_handle.clone(),
                dm_id.clone(),
                info.name.clone(),
                true,
                board_key.epoch,
                None, // Secret key is NEVER in plaintext ticket; only in X25519 `sealed_key`!
                BTreeMap::from([("*".into(), vec!["all".into()])]),
                Some(target_pk.clone()),
                local_peers,
                now_ms,
                None,
            )?;
            let ticket_encoded = ticket.encode()?;
            let _ = self
                .commit_events(
                    &dm_id,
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

            // Collect candidate peer bootstraps (prefer verified `peer_ep:{target_pk}` mapping first!)
            let all_peers = self.storage.list_peers(None)?;
            let mut candidates: Vec<BoardPeer> = Vec::new();
            if let Ok(Some(known_ep)) = self.storage.get_meta(&format!("peer_ep:{target_pk}")) {
                if let Some(found) = all_peers.iter().find(|p| p.endpoint_id == known_ep) {
                    candidates.push(found.clone());
                } else if !known_ep.trim().is_empty() {
                    candidates.push(BoardPeer {
                        board_id: dm_id.clone(),
                        endpoint_id: known_ep,
                        relay_url: None,
                        direct_addrs: vec![],
                        last_seen_ms: now_ms,
                        last_sync_ms: 0,
                    });
                }
            }
            for p in all_peers {
                if !candidates.iter().any(|c| c.endpoint_id == p.endpoint_id) {
                    candidates.push(p);
                }
            }

            for cand in candidates {
                let boot = PeerBootstrap {
                    endpoint_id: cand.endpoint_id.clone(),
                    relay_url: cand.relay_url.clone(),
                    direct_addrs: cand.direct_addrs.clone(),
                };
                if let Ok(peer_pk) = self.network.add_peer_bootstrap(&boot)
                    && offer_dm_to_peer(
                        ep,
                        &self.storage,
                        &kp,
                        &dm_id,
                        peer_pk,
                        ticket_encoded.clone(),
                        sealed_key.clone(),
                    )
                    .await
                    .is_ok()
                {
                    let _ = self.storage.upsert_peer(&BoardPeer {
                        board_id: dm_id.clone(),
                        endpoint_id: cand.endpoint_id.clone(),
                        relay_url: cand.relay_url.clone(),
                        direct_addrs: cand.direct_addrs.clone(),
                        last_seen_ms: now_ms,
                        last_sync_ms: now_ms,
                    });
                    let _ = self
                        .storage
                        .set_meta(&format!("peer_ep:{target_pk}"), &cand.endpoint_id);
                    let _ = self.network.ensure_board_topic(&dm_id, vec![peer_pk]).await;
                    break;
                }
            }
        }

        let seq = self.storage.max_local_seq(&dm_id).unwrap_or(0);
        self.emit_update(&dm_id, "dm", seq);
        self.emit_update("__dm__", "dm", seq);
        Ok(info)
    }

    /// Open (or create) a local-only E2EE Direct Message board with an agent profile (e.g. `agy/architect`).
    /// Zero remote peers are added, so messages never leave this machine over Iroh.
    pub async fn open_agent_dm(&self, agent_profile: &str) -> CoreResult<BoardInfo> {
        let clean = agent_profile.trim();
        if clean.is_empty() {
            return Err(CoreError::BadRequest("agent profile is required".into()));
        }
        let my_pk = self.principal_pubkey().await.to_ascii_lowercase();
        let my_handle = self.identity_handle().await;
        let dm_id = dm_board_id_for_agent(&my_pk, clean);
        let now_ms = HlcClock::now_ms();
        let kp = self.identity_keypair().await;

        let info = if let Some(existing) = self.storage.get_board(&dm_id)? {
            existing
        } else {
            let dm_name = format!("dm-agent:{clean}");
            let info = BoardInfo {
                board_id: dm_id.clone(),
                name: dm_name.clone(),
                creator_pubkey: my_pk.clone(),
                private: true,
                revocation_policy: "strict_drop".into(),
                current_epoch: 1,
                blind_replica: false,
                created_at_ms: now_ms,
            };
            self.storage.upsert_board(&info)?;
            let key = BoardKeyEpoch::generate(1);
            self.storage.put_board_key(&dm_id, &key)?;

            let seq = self
                .storage
                .next_author_sequence(&dm_id, &kp.public_key_hex())?;
            let hlc = self.clock.tick();
            let genesis = SignedEvent::create_and_sign(
                &kp,
                my_pk.clone(),
                None,
                self.default_delegation().await,
                dm_id.clone(),
                vec![],
                seq,
                hlc,
                now_ms,
                "board.created",
                json!({
                    "name": dm_name,
                    "private": true,
                    "revocation_policy": "strict_drop",
                    "creator_handle": my_handle,
                    "dm": true,
                    "agent_dm": clean,
                }),
            )?;
            let env = WireEnvelope::seal(&genesis, Some(&key))?;
            self.storage.ingest_envelope(&env, Some(&kp))?;

            let (_, _, _, seen) = self.build_actor_payload(None).await;
            let _ = self
                .commit_events(
                    &dm_id,
                    vec![
                        ("actor.seen".into(), seen, None, None),
                        (
                            "channel.created".into(),
                            json!({ "channel": "dm" }),
                            None,
                            None,
                        ),
                    ],
                )
                .await?;
            info
        };

        let _ = self.storage.set_meta(
            &format!("dm_meta:{dm_id}"),
            &json!({
                "kind": "agent",
                "target_id": clean,
                "label": clean,
            })
            .to_string(),
        );

        let seq = self.storage.max_local_seq(&dm_id).unwrap_or(0);
        self.emit_update(&dm_id, "dm", seq);
        self.emit_update("__dm__", "dm", seq);
        Ok(info)
    }

    pub async fn list_direct_messages(
        &self,
        workspace_members: &[Value],
    ) -> CoreResult<Vec<DirectMessageSummary>> {
        let my_pk = self.principal_pubkey().await.to_ascii_lowercase();
        let my_handle = self.identity_handle().await;
        let all_boards = self.storage.list_boards()?;
        let mut out = Vec::new();

        for b in all_boards {
            if !is_dm_board_id(&b.board_id) {
                continue;
            }
            let meta = self
                .storage
                .get_meta(&format!("dm_meta:{}", b.board_id))
                .ok()
                .flatten()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok());
            let msgs: Vec<FoldedMessage> = self
                .storage
                .get_messages(&b.board_id)
                .unwrap_or_default()
                .into_iter()
                .filter(|m| !m.deleted)
                .collect();
            let last_msg = msgs.iter().max_by(|a, b| a.created_at.cmp(&b.created_at));

            let is_agent = b.name.starts_with("dm-agent:")
                || meta
                    .as_ref()
                    .and_then(|m| m.get("kind").and_then(|v| v.as_str()))
                    == Some("agent");

            let (kind, target_id, label, subtitle) = if is_agent {
                let prof = b
                    .name
                    .strip_prefix("dm-agent:")
                    .map(str::to_string)
                    .or_else(|| {
                        meta.as_ref()
                            .and_then(|m| m.get("target_id").and_then(|v| v.as_str()))
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| "agent".into());
                (
                    "agent".to_string(),
                    prof.clone(),
                    prof,
                    "E2EE · local only".to_string(),
                )
            } else {
                let dm_members = self.storage.get_members(&b.board_id).unwrap_or_default();
                let other_member = dm_members.iter().find(|m| {
                    m.get("pubkey")
                        .and_then(|v| v.as_str())
                        .is_some_and(|pk| !pk.eq_ignore_ascii_case(&my_pk))
                });
                let target_pk = other_member
                    .and_then(|m| m.get("pubkey").and_then(|v| v.as_str()))
                    .map(str::to_string)
                    .or_else(|| {
                        meta.as_ref()
                            .and_then(|m| m.get("target_id").and_then(|v| v.as_str()))
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| {
                        if !b.creator_pubkey.eq_ignore_ascii_case(&my_pk) {
                            b.creator_pubkey.clone()
                        } else {
                            String::new()
                        }
                    });
                let label = other_member
                    .and_then(|m| m.get("handle").and_then(|v| v.as_str()))
                    .map(str::to_string)
                    .or_else(|| {
                        workspace_members
                            .iter()
                            .find(|m| {
                                m.get("pubkey")
                                    .and_then(|v| v.as_str())
                                    .is_some_and(|pk| pk.eq_ignore_ascii_case(&target_pk))
                            })
                            .and_then(|m| m.get("handle").and_then(|v| v.as_str()))
                            .map(str::to_string)
                    })
                    .or_else(|| {
                        meta.as_ref()
                            .and_then(|m| m.get("label").and_then(|v| v.as_str()))
                            .map(str::to_string)
                    })
                    .or_else(|| {
                        // Parse "dm:alice:bob" -> pick the handle that isn't ours
                        b.name.strip_prefix("dm:").and_then(|rest| {
                            let mut parts = rest.split(':');
                            let a = parts.next()?;
                            let c = parts.next()?;
                            Some(
                                if a.eq_ignore_ascii_case(&my_handle) {
                                    c
                                } else {
                                    a
                                }
                                .to_string(),
                            )
                        })
                    })
                    .unwrap_or_else(|| "peer".into());
                (
                    "peer".to_string(),
                    target_pk,
                    label,
                    "E2EE · 1-to-1 QUIC".to_string(),
                )
            };

            out.push(DirectMessageSummary {
                board_id: b.board_id,
                kind,
                target_id,
                label,
                subtitle,
                private: b.private,
                message_count: msgs.len() as i64,
                last_message_preview: last_msg.map(|m| m.text.chars().take(72).collect::<String>()),
                last_message_at: last_msg.map(|m| m.created_at.clone()),
            });
        }

        out.sort_by(|a, b| {
            b.last_message_at
                .cmp(&a.last_message_at)
                .then_with(|| a.label.cmp(&b.label))
        });
        Ok(out)
    }

    /// Sign, seal, store, materialize, and gossip-broadcast events atomically under the board lock.
    pub async fn commit_events(
        &self,
        board_id: &str,
        items: Vec<(String, Value, Option<String>, Option<DelegationGrant>)>,
    ) -> CoreResult<(Vec<SignedEvent>, i64)> {
        let lock = self.board_lock(board_id).await;
        let _guard = lock.lock().await;

        let board = self
            .storage
            .get_board(board_id)?
            .ok_or_else(|| CoreError::NotFound(format!("board not found: {board_id}")))?;
        let board_key = if board.private {
            self.storage.current_board_key(board_id)?
        } else {
            None
        };
        let kp = self.identity_keypair().await;
        let principal_pk = self.principal_pubkey().await;
        let default_del = self.default_delegation().await;
        let is_dm = is_dm_board_id(board_id);

        let mut parents = self.storage.current_heads(board_id)?;
        let mut next_seq_by_author: HashMap<String, u64> = HashMap::new();
        let mut batch_msg_channels: HashMap<String, String> = HashMap::new();
        let mut auth_cache: Option<atlify_board_protocol::BoardAuthState> = None;

        let mut signed_list = Vec::with_capacity(items.len());
        let mut envelopes = Vec::with_capacity(items.len());

        for (event_type, payload, profile, delegation) in items {
            let mut signer_kp = kp.clone();
            let mut active_del = delegation.or_else(|| default_del.clone());
            let mut enforce_agent_authz = false;

            if active_del.is_none()
                && let Some(prof) = profile.as_deref().map(str::trim).filter(|s| !s.is_empty())
            {
                if is_dm {
                    if self.is_agent_paused_anywhere(prof)? {
                        return Err(CoreError::Forbidden(format!(
                            "agent '{prof}' is paused by host"
                        )));
                    }
                } else if let Some(stored) = self.load_agent_delegation(board_id, prof)? {
                    if stored.policy.paused {
                        return Err(CoreError::Forbidden(format!(
                            "agent '{prof}' is paused by host"
                        )));
                    }
                    signer_kp = IdentityKeypair::from_hex(&stored.secret_key_hex)?;
                    active_del = Some(stored.grant);
                    enforce_agent_authz = true;
                }
            }

            let author_pk = signer_kp.public_key_hex();
            let seq = match next_seq_by_author.get_mut(&author_pk) {
                Some(cur) => {
                    *cur += 1;
                    *cur
                }
                None => {
                    let first = self.storage.next_author_sequence(board_id, &author_pk)?;
                    next_seq_by_author.insert(author_pk.clone(), first);
                    first
                }
            };

            let hlc = self.clock.tick();
            let ts = hlc.wall_ms;
            let ev = SignedEvent::create_and_sign(
                &signer_kp,
                principal_pk.clone(),
                profile.clone(),
                active_del,
                board_id.to_string(),
                parents.clone(),
                seq,
                hlc,
                ts,
                event_type.clone(),
                payload.clone(),
            )?;

            if enforce_agent_authz {
                let auth = match &auth_cache {
                    Some(a) => a,
                    None => {
                        auth_cache = Some(self.storage.get_board_auth_state(board_id)?);
                        auth_cache.as_ref().expect("populated")
                    }
                };
                let target_ch = payload
                    .get("channel")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .or_else(|| {
                        let ref_id = payload
                            .get("msg_id")
                            .or_else(|| payload.get("id"))
                            .or_else(|| payload.get("re"))
                            .and_then(|v| v.as_str())?;
                        batch_msg_channels.get(ref_id).cloned().or_else(|| {
                            self.storage
                                .get_message(board_id, ref_id)
                                .ok()
                                .flatten()
                                .map(|m| m.channel)
                        })
                    });
                if let Err(err) = check_event_authorization(auth, &ev, target_ch.as_deref()) {
                    let prof_label = profile.as_deref().unwrap_or("agent");
                    return Err(CoreError::Forbidden(format!(
                        "agent '{prof_label}' denied: {err}"
                    )));
                }
            }

            if event_type == "message.posted"
                && let Some(ch) = payload.get("channel").and_then(|v| v.as_str())
            {
                batch_msg_channels.insert(message_id_from_event_id(&ev.id), ch.to_string());
            }

            let env = WireEnvelope::seal(&ev, board_key.as_ref())?;
            parents = vec![ev.id.clone()];
            signed_list.push(ev);
            envelopes.push(env);
        }

        let max_seq = self.storage.ingest_envelopes_batch(&envelopes, Some(&kp))?;

        self.emit_update(board_id, "commit", max_seq);

        for env in envelopes {
            let payload = GossipPayload::EventEnvelope {
                board_id: board_id.to_string(),
                envelope: env,
            };
            let _ = self.network.broadcast_gossip(board_id, &payload).await;
        }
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

    // -------------------------------------------------------------------------
    // Identity, Invites, Peering, Sync, Revocation, Export/Import, Doctor
    // -------------------------------------------------------------------------

    pub async fn create_invite(
        &self,
        board_ref: &str,
        can: Option<BTreeMap<String, Vec<String>>>,
        expires_in_s: Option<u64>,
        invitee_pubkey: Option<String>,
    ) -> CoreResult<(InviteTicket, String)> {
        let board = self.resolve_board(board_ref).await?;
        let kp = self.identity_keypair().await;
        let handle = self.identity_handle().await;
        let now_ms = HlcClock::now_ms();
        let expires_at_ms = expires_in_s.map(|s| now_ms.saturating_add(s.saturating_mul(1000)));
        let board_key = if board.private {
            self.storage.current_board_key(&board.board_id)?
        } else {
            None
        };
        let mut peers = Vec::new();
        if let Some(boot) = self.network.local_bootstrap() {
            peers.push(boot);
        }
        for p in self.storage.list_peers(Some(&board.board_id))? {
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
        let _ = self
            .commit_events(
                &board.board_id,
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

    pub async fn join_by_ticket(
        &self,
        ticket_str: &str,
        blind_mode: bool,
    ) -> CoreResult<(BoardInfo, Vec<SyncResult>)> {
        let ticket = InviteTicket::decode(ticket_str.trim())?;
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
            .ensure_board_topic(&ticket.board_id, peer_eps)
            .await;

        let mut results = self.sync_board(&ticket.board_id).await?;

        if !blind_mode {
            let handle = self.identity_handle().await;
            let (_, _, _, seen) = self.build_actor_payload(None).await;
            let _ = self
                .commit_events(
                    &ticket.board_id,
                    vec![
                        (
                            "member.joined".into(),
                            json!({
                                "handle": handle,
                                "ticket": ticket,
                            }),
                            None,
                            None,
                        ),
                        ("actor.seen".into(), seen, None, None),
                    ],
                )
                .await?;
            let push_res = self.sync_board(&ticket.board_id).await?;
            results = merge_sync_results(results, push_res);
        }

        let updated = self
            .storage
            .get_board(&ticket.board_id)?
            .unwrap_or(board_info);
        let max_seq = self.storage.max_local_seq(&updated.board_id)?;
        self.emit_update(&updated.board_id, "member.joined", max_seq);
        Ok((updated, results))
    }

    pub async fn add_peer(
        &self,
        board_ref: &str,
        peer: PeerBootstrap,
        quorum: bool,
    ) -> CoreResult<String> {
        let board = self.resolve_board(board_ref).await?;
        let ep = self.network.add_peer_bootstrap(&peer)?;
        let now_ms = HlcClock::now_ms();
        self.storage.upsert_peer(&BoardPeer {
            board_id: board.board_id.clone(),
            endpoint_id: peer.endpoint_id.clone(),
            relay_url: peer.relay_url,
            direct_addrs: peer.direct_addrs,
            last_seen_ms: now_ms,
            last_sync_ms: 0,
        })?;
        let _ = self
            .network
            .ensure_board_topic(&board.board_id, vec![ep])
            .await;
        if quorum {
            let mut qp = self.quorum_peers.write().await;
            if !qp.contains(&ep) {
                qp.push(ep);
            }
        }
        Ok(ep.to_string())
    }

    pub async fn list_peers(&self, board_ref: Option<&str>) -> CoreResult<Vec<BoardPeer>> {
        let bid = match board_ref {
            Some(r) => Some(self.resolve_board(r).await?.board_id),
            None => None,
        };
        Ok(self.storage.list_peers(bid.as_deref())?)
    }

    pub async fn sync_board(&self, board_ref: &str) -> CoreResult<Vec<SyncResult>> {
        let board = self.resolve_board(board_ref).await?;
        let Some(ep) = self.network.endpoint().cloned() else {
            return Ok(vec![]);
        };
        let kp = self.identity_keypair().await;
        let peers = self.storage.list_peers(Some(&board.board_id))?;
        let mut seen_eps = std::collections::HashSet::new();
        let mut join_set = tokio::task::JoinSet::new();

        for peer in peers {
            if !seen_eps.insert(peer.endpoint_id.clone()) {
                continue;
            }
            let boot = PeerBootstrap {
                endpoint_id: peer.endpoint_id.clone(),
                relay_url: peer.relay_url.clone(),
                direct_addrs: peer.direct_addrs.clone(),
            };
            if let Ok(peer_pk) = self.network.add_peer_bootstrap(&boot) {
                let ep = ep.clone();
                let storage = self.storage.clone();
                let kp = kp.clone();
                let board_id = board.board_id.clone();
                let board_events_tx = self.board_events_tx.clone();
                let peer_ep_str = peer.endpoint_id.clone();
                join_set.spawn(async move {
                    match sync_board_with_peer(
                        &ep,
                        &storage,
                        &kp,
                        &board_id,
                        peer_pk,
                        &board_events_tx,
                    )
                    .await
                    {
                        Ok(res) => Some(res),
                        Err(e) => {
                            debug!("sync with {} on {} failed: {e}", peer_ep_str, board_id);
                            None
                        }
                    }
                });
            }
        }

        let mut results = Vec::new();
        let mut received_any = false;
        while let Some(joined) = join_set.join_next().await {
            if let Ok(Some(res)) = joined {
                if res.received > 0 {
                    received_any = true;
                }
                results.push(res);
            }
        }
        if received_any {
            let seq = self.storage.max_local_seq(&board.board_id).unwrap_or(0);
            self.emit_update(&board.board_id, "sync", seq);
        }
        Ok(results)
    }

    pub async fn revoke_member(&self, board_ref: &str, target_pubkey: &str) -> CoreResult<u32> {
        let board = self.resolve_board(board_ref).await?;
        let trimmed = target_pubkey.trim();
        let target = trimmed
            .strip_prefix("atlify-board:user:")
            .unwrap_or(trimmed)
            .trim()
            .to_ascii_lowercase();
        self.commit_events(
            &board.board_id,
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
            let members = self.storage.get_members(&board.board_id)?;
            let mut sealed_keys = Vec::new();
            for m in members {
                if m.get("revoked").and_then(|v| v.as_bool()).unwrap_or(false) {
                    continue;
                }
                if let Some(pk) = m.get("pubkey").and_then(|v| v.as_str())
                    && let Ok(sealed) =
                        seal_key_for_recipient(pk, &next_key.secret, &board.board_id, new_epoch)
                {
                    sealed_keys.push(sealed);
                }
            }
            self.commit_events(
                &board.board_id,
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
            self.storage.put_board_key(&board.board_id, &next_key)?;
        }
        Ok(new_epoch)
    }

    fn load_agent_delegation(
        &self,
        board_id: &str,
        profile: &str,
    ) -> CoreResult<Option<StoredAgentDelegation>> {
        let board_key = agent_policy_meta_key(board_id, profile);
        if let Some(raw) = self.storage.get_meta(&board_key)?
            && let Ok(stored) = serde_json::from_str::<StoredAgentDelegation>(&raw)
        {
            return Ok(Some(stored));
        }
        let global_key = agent_policy_meta_key("*", profile);
        if let Some(raw) = self.storage.get_meta(&global_key)?
            && let Ok(stored) = serde_json::from_str::<StoredAgentDelegation>(&raw)
        {
            return Ok(Some(stored));
        }
        Ok(None)
    }

    fn is_agent_paused_anywhere(&self, profile: &str) -> CoreResult<bool> {
        let suffix = format!(":{}", profile.trim().to_ascii_lowercase());
        for (k, raw) in self.storage.list_meta_prefix("agent_policy:")? {
            if k.ends_with(&suffix)
                && let Ok(stored) = serde_json::from_str::<StoredAgentDelegation>(&raw)
                && stored.policy.paused
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub async fn list_agent_policies(&self, board_ref: &str) -> CoreResult<Vec<AgentPolicy>> {
        let board = self.resolve_board(board_ref).await?;
        let mut by_prof: BTreeMap<String, AgentPolicy> = BTreeMap::new();
        for (_, raw) in self.storage.list_meta_prefix("agent_policy:*:")? {
            if let Ok(stored) = serde_json::from_str::<StoredAgentDelegation>(&raw) {
                by_prof.insert(stored.policy.profile.to_ascii_lowercase(), stored.policy);
            }
        }
        let prefix = format!("agent_policy:{}:", board.board_id);
        for (_, raw) in self.storage.list_meta_prefix(&prefix)? {
            if let Ok(stored) = serde_json::from_str::<StoredAgentDelegation>(&raw) {
                by_prof.insert(stored.policy.profile.to_ascii_lowercase(), stored.policy);
            }
        }
        Ok(by_prof.into_values().collect())
    }

    /// Create or update a local agent's persistent RBAC policy + scoped Ed25519 DelegationGrant.
    /// Immediately enforced on every local `--as <profile>` write AND cryptographically verified
    /// by remote P2P peers on replicated events.
    pub async fn set_agent_policy(
        &self,
        board_ref: &str,
        profile: &str,
        role: Option<&str>,
        can: Option<BTreeMap<String, Vec<String>>>,
        paused: bool,
        expires_in_s: Option<u64>,
    ) -> CoreResult<AgentPolicy> {
        let clean = profile.trim();
        if clean.is_empty() {
            return Err(CoreError::BadRequest("agent profile is required".into()));
        }
        let board = self.resolve_board(board_ref).await?;
        let existing = self.load_agent_delegation(&board.board_id, clean)?;
        let delegate_kp = match &existing {
            Some(s) => IdentityKeypair::from_hex(&s.secret_key_hex)
                .unwrap_or_else(|_| IdentityKeypair::generate()),
            None => IdentityKeypair::generate(),
        };

        let effective_paused = paused
            || role.is_some_and(|r| {
                matches!(
                    r.trim().to_ascii_lowercase().as_str(),
                    "paused" | "deny" | "none"
                )
            });
        let effective_can = if effective_paused {
            BTreeMap::new()
        } else if let Some(c) = can {
            c
        } else {
            let perms = role_to_permissions(role.unwrap_or("contributor"));
            // Preserve previously configured channel scopes when changing only the role preset.
            let channels: Vec<String> = existing
                .as_ref()
                .filter(|s| !s.policy.can.is_empty())
                .map(|s| s.policy.can.keys().cloned().collect())
                .unwrap_or_else(|| vec!["*".into()]);
            channels.into_iter().map(|ch| (ch, perms.clone())).collect()
        };

        let effective_role = classify_role_from_can(&effective_can, effective_paused);
        let id = self.identity.read().await;
        let now_ms = HlcClock::now_ms();
        let expires_at_ms = expires_in_s.map(|s| now_ms.saturating_add(s * 1000));
        let grant = DelegationGrant::issue(
            &id.keypair,
            id.handle.clone(),
            delegate_kp.public_key_hex(),
            DelegationKind::Agent,
            Some(clean.to_string()),
            Some(board.board_id.clone()),
            effective_can.clone(),
            now_ms,
            expires_at_ms,
        )?;
        let token = grant.encode_token()?;
        drop(id);

        let policy = AgentPolicy {
            profile: clean.to_string(),
            role: effective_role,
            can: effective_can.clone(),
            paused: effective_paused,
            delegate_pubkey: delegate_kp.public_key_hex(),
            token,
            updated_at_ms: now_ms,
            expires_at_ms,
        };
        let stored = StoredAgentDelegation {
            policy: policy.clone(),
            grant: grant.clone(),
            secret_key_hex: delegate_kp.secret_key_hex(),
        };
        let key = agent_policy_meta_key(&board.board_id, clean);
        let serialized =
            serde_json::to_string(&stored).map_err(|e| CoreError::Internal(e.to_string()))?;
        self.storage.set_meta(&key, &serialized)?;

        // Advertise the updated agent scope to local & remote peers via `actor.seen`.
        if !is_dm_board_id(&board.board_id) {
            let (_, _, _, mut seen) = self.build_actor_payload(Some(clean)).await;
            if effective_paused {
                if let Some(obj) = seen.as_object_mut() {
                    obj.insert("delegation_can".into(), json!({}));
                }
                let _ = self
                    .commit_events(
                        &board.board_id,
                        vec![("actor.seen".into(), seen, None, None)],
                    )
                    .await;
            } else {
                let _ = self
                    .commit_events(
                        &board.board_id,
                        vec![("actor.seen".into(), seen, Some(clean.to_string()), None)],
                    )
                    .await;
            }
        }
        let seq = self.storage.max_local_seq(&board.board_id).unwrap_or(0);
        self.emit_update(&board.board_id, "agent_policy", seq);
        Ok(policy)
    }

    pub async fn remove_agent_policy(&self, board_ref: &str, profile: &str) -> CoreResult<()> {
        let board = self.resolve_board(board_ref).await?;
        let key = agent_policy_meta_key(&board.board_id, profile);
        self.storage.delete_meta(&key)?;
        let global_key = agent_policy_meta_key("*", profile);
        self.storage.delete_meta(&global_key)?;
        let seq = self.storage.max_local_seq(&board.board_id).unwrap_or(0);
        self.emit_update(&board.board_id, "agent_policy", seq);
        Ok(())
    }

    pub async fn issue_delegation(
        &self,
        profile: String,
        kind: DelegationKind,
        can: BTreeMap<String, Vec<String>>,
        board_id: Option<String>,
        expires_in_s: Option<u64>,
    ) -> CoreResult<(DelegationGrant, String, String)> {
        let clean = profile.trim().to_string();
        let scope_board = board_id.clone().unwrap_or_else(|| "*".into());
        let existing = self.load_agent_delegation(&scope_board, &clean)?;
        let delegate_kp = match &existing {
            Some(s) => IdentityKeypair::from_hex(&s.secret_key_hex)
                .unwrap_or_else(|_| IdentityKeypair::generate()),
            None => IdentityKeypair::generate(),
        };
        let id = self.identity.read().await;
        let now_ms = HlcClock::now_ms();
        let expires_at_ms = expires_in_s.map(|s| now_ms.saturating_add(s * 1000));
        let grant = DelegationGrant::issue(
            &id.keypair,
            id.handle.clone(),
            delegate_kp.public_key_hex(),
            kind,
            Some(clean.clone()),
            board_id.clone(),
            can.clone(),
            now_ms,
            expires_at_ms,
        )?;
        let token = grant.encode_token()?;
        drop(id);

        if kind == DelegationKind::Agent && !clean.is_empty() {
            let paused = can.is_empty();
            let policy = AgentPolicy {
                profile: clean.clone(),
                role: classify_role_from_can(&can, paused),
                can: can.clone(),
                paused,
                delegate_pubkey: delegate_kp.public_key_hex(),
                token: token.clone(),
                updated_at_ms: now_ms,
                expires_at_ms,
            };
            let stored = StoredAgentDelegation {
                policy,
                grant: grant.clone(),
                secret_key_hex: delegate_kp.secret_key_hex(),
            };
            let meta_key = agent_policy_meta_key(&scope_board, &clean);
            let serialized =
                serde_json::to_string(&stored).map_err(|e| CoreError::Internal(e.to_string()))?;
            let _ = self.storage.set_meta(&meta_key, &serialized);
            if let Some(bid) = &board_id
                && !is_dm_board_id(bid)
            {
                let (_, _, _, seen) = self.build_actor_payload(Some(&clean)).await;
                let _ = self
                    .commit_events(bid, vec![("actor.seen".into(), seen, Some(clean), None)])
                    .await;
                let seq = self.storage.max_local_seq(bid).unwrap_or(0);
                self.emit_update(bid, "agent_policy", seq);
            }
        }

        Ok((grant, token, delegate_kp.secret_key_hex()))
    }

    pub async fn export_identity_backup(&self, passphrase: &str) -> CoreResult<String> {
        let id = self.identity.read().await;
        Ok(id.export_backup(passphrase)?)
    }

    pub async fn rotate_identity(&self) -> CoreResult<KeyRotationProof> {
        let now_ms = HlcClock::now_ms();
        let proof = {
            let mut id = self.identity.write().await;
            id.rotate(now_ms)?
        };
        for b in self.storage.list_boards()? {
            if !b.blind_replica {
                let _ = self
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
        Ok(proof)
    }

    pub async fn export_archive(&self, board_ref: &str) -> CoreResult<Value> {
        let board = self.resolve_board(board_ref).await?;
        Ok(self.storage.export_board_bundle(&board.board_id)?)
    }

    pub async fn import_archive(&self, bundle: &Value) -> CoreResult<(String, usize)> {
        let kp = self.identity_keypair().await;
        let res = self.storage.import_board_bundle(bundle, Some(&kp))?;
        let seq = self.storage.max_local_seq(&res.0).unwrap_or(0);
        self.emit_update(&res.0, "import", seq);
        Ok(res)
    }

    pub async fn doctor(&self) -> CoreResult<DoctorReport> {
        let sqlite_integrity = self
            .storage
            .with_conn(|c| {
                let ok: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
                Ok(ok == "ok")
            })
            .unwrap_or(false);
        let mut board_statuses = Vec::new();
        for b in self.storage.list_boards()? {
            let stats = self.storage.board_sync_stats(&b.board_id)?;
            let peers = self.storage.list_peers(Some(&b.board_id))?;
            board_statuses.push(DoctorBoardStatus {
                board_id: b.board_id,
                name: b.name,
                private: b.private,
                blind_replica: b.blind_replica,
                epoch: b.current_epoch,
                peer_count: peers.len(),
                stats,
            });
        }
        Ok(DoctorReport {
            ok: sqlite_integrity,
            version: env!("CARGO_PKG_VERSION").into(),
            storage_dir: self.storage_dir.display().to_string(),
            sqlite_integrity,
            task_mode: self.task_mode,
            identity: self.whoami().await,
            boards: board_statuses,
        })
    }

    // -------------------------------------------------------------------------
    // Channels
    // -------------------------------------------------------------------------

    pub async fn list_channels(&self, board_ref: &str) -> CoreResult<Vec<FoldedChannel>> {
        let board = self.resolve_board(board_ref).await?;
        Ok(self.storage.get_channels(&board.board_id)?)
    }

    pub async fn create_channel(
        &self,
        board_ref: &str,
        channel: &str,
        profile: Option<&str>,
    ) -> CoreResult<FoldedChannel> {
        let ch = normalize_channel(channel)?;
        let board = self.resolve_board(board_ref).await?;
        let (_, _, by, seen) = self.build_actor_payload(profile).await;
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    "channel.created".into(),
                    json!({ "channel": ch, "by": by }),
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;
        Ok(self
            .storage
            .get_channels(&board.board_id)?
            .into_iter()
            .find(|c| c.path == ch)
            .unwrap_or(FoldedChannel {
                path: ch,
                last_seq: 0,
                message_count: 0,
                thread_count: 0,
            }))
    }

    pub async fn rename_channel(
        &self,
        board_ref: &str,
        from: &str,
        to: &str,
        profile: Option<&str>,
    ) -> CoreResult<()> {
        let from_ch = normalize_channel(from)?;
        let to_ch = normalize_channel(to)?;
        let board = self.resolve_board(board_ref).await?;
        let (_, _, by, seen) = self.build_actor_payload(profile).await;
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    "channel.renamed".into(),
                    json!({ "from": from_ch, "to": to_ch, "by": by }),
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Messages, Threads, Reactions, Labels, Search, Typing
    // -------------------------------------------------------------------------

    pub async fn post(&self, board_ref: &str, input: PostInput) -> CoreResult<FoldedMessage> {
        let channel = normalize_channel(&input.channel)?;
        if input.text.trim().is_empty() && input.attachments.is_empty() {
            return Err(CoreError::BadRequest(
                "message requires non-empty text or at least one attachment".into(),
            ));
        }
        let board = self.resolve_board(board_ref).await?;
        if let Some(cid) = &input.client_id
            && let Some(existing) = self
                .storage
                .get_message_by_client_id(&board.board_id, cid)?
        {
            return Ok(existing);
        }

        let (_, _, by, seen) = self.build_actor_payload(input.profile.as_deref()).await;
        let resolved_atts = self.resolve_attachment_refs(&board.board_id, &input.attachments)?;

        let payload = json!({
            "channel": channel,
            "text": input.text,
            "labels": input.labels,
            "attachments": resolved_atts,
            "clientId": input.client_id,
            "by": by,
        });
        let (evs, _) = self
            .commit_events(
                &board.board_id,
                vec![
                    ("actor.seen".into(), seen, input.profile.clone(), None),
                    ("message.posted".into(), payload, input.profile, None),
                ],
            )
            .await?;
        let msg_id = message_id_from_event_id(&evs[1].id);
        self.storage
            .get_message(&board.board_id, &msg_id)?
            .ok_or_else(|| CoreError::Internal("posted message missing from store".into()))
    }

    pub async fn reply(&self, board_ref: &str, input: ReplyInput) -> CoreResult<FoldedMessage> {
        if input.text.trim().is_empty() && input.attachments.is_empty() {
            return Err(CoreError::BadRequest(
                "reply requires non-empty text or at least one attachment".into(),
            ));
        }
        let board = self.resolve_board(board_ref).await?;
        let target_id = strip_msg_hash(&input.re);
        let target = self
            .storage
            .get_message(&board.board_id, target_id)?
            .ok_or_else(|| CoreError::NotFound(format!("message not found: {target_id}")))?;
        let root_id = target.re.clone().unwrap_or_else(|| target.msg_id.clone());
        let root = self
            .storage
            .get_message(&board.board_id, &root_id)?
            .unwrap_or(target);

        let (actor_id, _, by, seen) = self.build_actor_payload(input.profile.as_deref()).await;
        let resolved_atts = self.resolve_attachment_refs(&board.board_id, &input.attachments)?;

        let payload = json!({
            "channel": root.channel,
            "re": root.msg_id,
            "thread": root.thread_key,
            "text": input.text,
            "labels": input.labels,
            "attachments": resolved_atts,
            "by": by,
        });
        let (evs, _) = self
            .commit_events(
                &board.board_id,
                vec![
                    (
                        "actor.seen".into(),
                        seen.clone(),
                        input.profile.clone(),
                        None,
                    ),
                    ("message.posted".into(), payload, input.profile, None),
                ],
            )
            .await?;

        // Immediately clear any active typing indicator for this actor on this thread
        // both locally and across connected peers so "X is typing..." disappears on send.
        let clear_actor = json!({
            "id": actor_id,
            "name": seen.get("name").cloned().unwrap_or_else(|| json!(actor_id)),
            "handle": seen.get("handle").cloned().unwrap_or_else(|| json!(actor_id)),
            "via": seen.get("via").cloned().unwrap_or(Value::Null),
        });
        self.clear_typing_for_actor(&board.board_id, &root.msg_id, &root.channel, clear_actor)
            .await;

        let msg_id = message_id_from_event_id(&evs[1].id);
        self.storage
            .get_message(&board.board_id, &msg_id)?
            .ok_or_else(|| CoreError::Internal("replied message missing from store".into()))
    }

    pub async fn edit_message(
        &self,
        board_ref: &str,
        msg_id: &str,
        text: String,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let board = self.resolve_board(board_ref).await?;
        let id = strip_msg_hash(msg_id);
        let msg = self
            .storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("message not found: {id}")))?;
        if msg.deleted {
            return Err(CoreError::Conflict("cannot edit deleted message".into()));
        }
        let my_principal = format!(
            "atlify-board:user:{}",
            self.principal_pubkey().await.to_ascii_lowercase()
        );
        if !msg.by_principal.eq_ignore_ascii_case(&my_principal) {
            return Err(CoreError::Forbidden(
                "only the message author can edit this message".into(),
            ));
        }
        let (caller_actor_id, _, by, seen) = self.build_actor_payload(profile).await;
        if profile.is_some() && !msg.by_actor.eq_ignore_ascii_case(&caller_actor_id) {
            return Err(CoreError::Forbidden(
                "agents can only edit their own messages".into(),
            ));
        }
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    "message.edited".into(),
                    json!({ "id": id, "text": text, "by": by }),
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;
        self.storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("message not found: {id}")))
    }

    pub async fn delete_message(
        &self,
        board_ref: &str,
        msg_id: &str,
        profile: Option<&str>,
    ) -> CoreResult<()> {
        let board = self.resolve_board(board_ref).await?;
        let id = strip_msg_hash(msg_id);
        let msg = self
            .storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("message not found: {id}")))?;
        let my_principal = format!(
            "atlify-board:user:{}",
            self.principal_pubkey().await.to_ascii_lowercase()
        );
        if !msg.by_principal.eq_ignore_ascii_case(&my_principal) {
            return Err(CoreError::Forbidden(
                "only the message author can delete this message".into(),
            ));
        }
        let (caller_actor_id, _, by, seen) = self.build_actor_payload(profile).await;
        if profile.is_some() && !msg.by_actor.eq_ignore_ascii_case(&caller_actor_id) {
            return Err(CoreError::Forbidden(
                "agents can only delete their own messages".into(),
            ));
        }
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    "message.deleted".into(),
                    json!({ "id": id, "by": by }),
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;
        Ok(())
    }

    pub async fn toggle_reaction(
        &self,
        board_ref: &str,
        msg_id: &str,
        emoji: &str,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let board = self.resolve_board(board_ref).await?;
        let id = strip_msg_hash(msg_id);
        let msg = self
            .storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("message not found: {id}")))?;
        if msg.deleted {
            return Err(CoreError::Conflict(
                "cannot react to deleted message".into(),
            ));
        }
        let (actor_id, _, by, seen) = self.build_actor_payload(profile).await;
        let canonical = atlify_board_storage::fold::canonical_emoji(emoji.trim());
        let already_reacted = msg
            .reactions
            .get(&canonical)
            .map(|v| v.contains(&actor_id))
            .unwrap_or(false);
        let ev_type = if already_reacted {
            "reaction.removed"
        } else {
            "reaction.added"
        };
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    ev_type.into(),
                    json!({ "id": id, "emoji": canonical, "by": by }),
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;
        self.storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("message not found: {id}")))
    }

    pub async fn set_labels(
        &self,
        board_ref: &str,
        msg_id: &str,
        set: BTreeMap<String, String>,
        unset: Vec<String>,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let board = self.resolve_board(board_ref).await?;
        let id = strip_msg_hash(msg_id);
        let msg = self
            .storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("message not found: {id}")))?;
        if msg.deleted {
            return Err(CoreError::Conflict("cannot label deleted message".into()));
        }
        if let Some(reserved) = set
            .keys()
            .chain(unset.iter())
            .find(|k| k.starts_with("board."))
        {
            return Err(CoreError::BadRequest(format!(
                "label `{reserved}` is managed by atlify-board — use task actions instead"
            )));
        }
        let (_, _, by, seen) = self.build_actor_payload(profile).await;
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    "labels.changed".into(),
                    json!({ "id": id, "set": set, "unset": unset, "by": by }),
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;
        self.storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("message not found: {id}")))
    }

    pub async fn get_thread(&self, board_ref: &str, msg_id: &str) -> CoreResult<ThreadDetail> {
        let board = self.resolve_board(board_ref).await?;
        let id = strip_msg_hash(msg_id);
        let target = self
            .storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("message not found: {id}")))?;
        let root_id = target.re.clone().unwrap_or_else(|| target.msg_id.clone());
        let all = self.storage.get_messages(&board.board_id)?;
        let root = all
            .iter()
            .find(|m| m.msg_id == root_id)
            .cloned()
            .ok_or_else(|| CoreError::NotFound(format!("thread root not found: {root_id}")))?;
        let mut replies: Vec<FoldedMessage> = all
            .into_iter()
            .filter(|m| m.re.as_deref() == Some(root.msg_id.as_str()))
            .collect();
        replies.sort_by_key(|m| m.topo_rank);
        Ok(ThreadDetail {
            message: root,
            replies,
        })
    }

    pub async fn list_threads(
        &self,
        board_ref: &str,
        channel: Option<&str>,
        text_query: Option<&str>,
        label_filter: Option<(&str, Option<&str>)>,
        limit: usize,
    ) -> CoreResult<Vec<ThreadSummary>> {
        let board = self.resolve_board(board_ref).await?;
        let all = self.storage.get_messages(&board.board_id)?;
        let mut replies_by_root: HashMap<String, Vec<FoldedMessage>> = HashMap::new();
        let mut roots = Vec::new();
        for m in all {
            if let Some(root_id) = &m.re {
                replies_by_root.entry(root_id.clone()).or_default().push(m);
            } else {
                roots.push(m);
            }
        }
        let q_lower = text_query
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase);
        let wants_tasks = label_filter.is_some_and(|(lk, _)| lk == "board.task");
        let mut summaries = Vec::new();
        for root in roots {
            if root.deleted {
                continue;
            }
            if root.task.is_some() && !wants_tasks {
                continue;
            }
            if let Some(ch) = channel {
                let norm = ch.trim_start_matches('#');
                if let Some(prefix) = norm.strip_suffix('/') {
                    if root.channel != prefix && !root.channel.starts_with(norm) {
                        continue;
                    }
                } else if root.channel != norm {
                    continue;
                }
            }
            let mut reps = replies_by_root.remove(&root.msg_id).unwrap_or_default();
            reps.sort_by_key(|r| r.topo_rank);
            if let Some((lk, lv)) = label_filter {
                let matches_root = root
                    .labels
                    .get(lk)
                    .map(|v| lv.is_none_or(|want| v == want))
                    .unwrap_or(false);
                let matches_reply = reps.iter().any(|r| {
                    r.labels
                        .get(lk)
                        .map(|v| lv.is_none_or(|want| v == want))
                        .unwrap_or(false)
                });
                if !matches_root && !matches_reply {
                    continue;
                }
            }
            if let Some(q) = &q_lower {
                let matches = root.text.to_lowercase().contains(q)
                    || reps
                        .iter()
                        .any(|r| !r.deleted && r.text.to_lowercase().contains(q));
                if !matches {
                    continue;
                }
            }
            let live_replies: Vec<FoldedMessage> =
                reps.into_iter().filter(|r| !r.deleted).collect();
            let latest_reply = live_replies.last().cloned();
            summaries.push(ThreadSummary {
                message: root,
                replies: live_replies.len(),
                latest_reply,
            });
        }
        summaries.sort_by_key(|s| s.message.last_activity_rank);
        if summaries.len() > limit {
            summaries = summaries.split_off(summaries.len() - limit);
        }
        Ok(summaries)
    }

    pub async fn activity_feed(
        &self,
        board_ref: &str,
        text_query: Option<&str>,
        limit: usize,
    ) -> CoreResult<Vec<FoldedMessage>> {
        let board = self.resolve_board(board_ref).await?;
        let mut msgs: Vec<FoldedMessage> = self
            .storage
            .get_messages(&board.board_id)?
            .into_iter()
            .filter(|m| !m.deleted)
            .collect();
        if let Some(q) = text_query.map(str::trim).filter(|s| !s.is_empty()) {
            let ql = q.to_lowercase();
            msgs.retain(|m| {
                m.text.to_lowercase().contains(&ql)
                    || m.channel.to_lowercase().contains(&ql)
                    || m.labels.iter().any(|(k, v)| {
                        k.to_lowercase().contains(&ql) || v.to_lowercase().contains(&ql)
                    })
            });
        }
        msgs.sort_by_key(|m| m.topo_rank);
        if msgs.len() > limit {
            msgs = msgs.split_off(msgs.len() - limit);
        }
        Ok(msgs)
    }

    pub async fn search_messages(
        &self,
        board_ref: &str,
        query: &str,
        channel: Option<&str>,
        limit: usize,
    ) -> CoreResult<Vec<FoldedMessage>> {
        let board = self.resolve_board(board_ref).await?;
        let fts_ids = self
            .storage
            .search_messages_fts(&board.board_id, query)
            .unwrap_or_default();
        let all = self.storage.get_messages(&board.board_id)?;
        let ql = query.to_lowercase();
        let mut out: Vec<FoldedMessage> = all
            .into_iter()
            .filter(|m| {
                !m.deleted
                    && channel.is_none_or(|ch| m.channel == ch.trim_start_matches('#'))
                    && (fts_ids.contains(&m.msg_id) || m.text.to_lowercase().contains(&ql))
            })
            .collect();
        out.sort_by_key(|m| m.topo_rank);
        if out.len() > limit {
            out = out.split_off(out.len() - limit);
        }
        Ok(out)
    }

    pub async fn poll_events(
        &self,
        board_ref: &str,
        after_seq: i64,
        limit: usize,
    ) -> CoreResult<(Vec<FoldedFeedEvent>, i64)> {
        let board = self.resolve_board(board_ref).await?;
        let evs = self
            .storage
            .get_feed_events_after(&board.board_id, after_seq, limit)?;
        let max_seq = self.storage.max_local_seq(&board.board_id)?;
        Ok((evs, max_seq))
    }

    pub async fn set_typing(
        &self,
        board_ref: &str,
        thread_id: &str,
        status: Option<String>,
        profile: Option<&str>,
    ) -> CoreResult<TypingEntry> {
        let board = self.resolve_board(board_ref).await?;
        let id = strip_msg_hash(thread_id);
        let msg = self
            .storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("message not found: {id}")))?;
        let trimmed_status = status.as_deref().map(str::trim).unwrap_or("");
        let is_clear = trimmed_status.is_empty();
        let clean_status = if is_clear {
            None
        } else {
            Some(trimmed_status.chars().take(50).collect::<String>())
        };
        let (actor_id, _, _, seen) = self.build_actor_payload(profile).await;
        let now_ms = HlcClock::now_ms() as i64;
        let expires_at_ms = if is_clear { 0 } else { now_ms + 8_000 };
        let actor_val = json!({
            "id": actor_id,
            "name": seen.get("name").cloned().unwrap_or_else(|| json!(actor_id)),
            "handle": seen.get("handle").cloned().unwrap_or_else(|| json!(actor_id)),
            "via": seen.get("via").cloned().unwrap_or(Value::Null),
        });
        let entry = TypingEntry {
            board_id: board.board_id.clone(),
            thread: msg.re.clone().unwrap_or(msg.msg_id),
            channel: msg.channel.clone(),
            actor: actor_val.clone(),
            status: clean_status.clone(),
            started_at_ms: now_ms,
            expires_at_ms,
        };
        self.record_typing_local(entry.clone()).await;
        let _ = self
            .network
            .broadcast_gossip(
                &board.board_id,
                &GossipPayload::Typing {
                    board_id: board.board_id.clone(),
                    thread_id: entry.thread.clone(),
                    channel: entry.channel.clone(),
                    actor: actor_val,
                    status: clean_status,
                    expires_at_ms,
                },
            )
            .await;
        let seq = self.storage.max_local_seq(&board.board_id)?;
        self.emit_update(&board.board_id, "typing", seq);
        Ok(entry)
    }

    async fn clear_typing_for_actor(
        &self,
        board_id: &str,
        thread_id: &str,
        channel: &str,
        actor_val: Value,
    ) {
        let entry = TypingEntry {
            board_id: board_id.to_string(),
            thread: thread_id.to_string(),
            channel: channel.to_string(),
            actor: actor_val.clone(),
            status: None,
            started_at_ms: HlcClock::now_ms() as i64,
            expires_at_ms: 0,
        };
        self.record_typing_local(entry).await;
        let _ = self
            .network
            .broadcast_gossip(
                board_id,
                &GossipPayload::Typing {
                    board_id: board_id.to_string(),
                    thread_id: thread_id.to_string(),
                    channel: channel.to_string(),
                    actor: actor_val,
                    status: None,
                    expires_at_ms: 0,
                },
            )
            .await;
        let seq = self.storage.max_local_seq(board_id).unwrap_or(0);
        self.emit_update(board_id, "typing", seq);
    }

    async fn record_typing_local(&self, entry: TypingEntry) {
        let now_ms = HlcClock::now_ms() as i64;
        let mut guard = self.typing.write().await;
        let list = guard.entry(entry.board_id.clone()).or_default();
        let actor_id = entry
            .actor
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        list.retain(|e| {
            e.expires_at_ms > now_ms
                && !(e.thread == entry.thread
                    && e.actor.get("id").and_then(|v| v.as_str()) == Some(actor_id.as_str()))
        });
        if entry.expires_at_ms > now_ms {
            list.push(entry);
        }
    }

    async fn prune_expired_typing(&self) {
        let now_ms = HlcClock::now_ms() as i64;
        let mut guard = self.typing.write().await;
        for list in guard.values_mut() {
            list.retain(|e| e.expires_at_ms > now_ms);
        }
    }

    pub async fn list_typing(&self, board_ref: &str) -> CoreResult<Vec<TypingEntry>> {
        let board = self.resolve_board(board_ref).await?;
        let now_ms = HlcClock::now_ms() as i64;
        let guard = self.typing.read().await;
        Ok(guard
            .get(&board.board_id)
            .map(|list| {
                list.iter()
                    .filter(|e| e.expires_at_ms > now_ms)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    // -------------------------------------------------------------------------
    // Attachments (Encrypted iroh-blobs)
    // -------------------------------------------------------------------------

    fn resolve_attachment_refs(&self, board_id: &str, ids: &[String]) -> CoreResult<Vec<Value>> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let att = self
                .storage
                .get_attachment(board_id, id)?
                .ok_or_else(|| CoreError::NotFound(format!("attachment not found: {id}")))?;
            out.push(json!({
                "id": att.id,
                "name": att.name,
                "type": att.mime_type,
                "size": att.size,
                "blake3_hash": att.blake3_hash,
            }));
        }
        Ok(out)
    }

    pub async fn upload_attachment(
        &self,
        board_ref: &str,
        data: Vec<u8>,
        name: String,
        mime_type: String,
        profile: Option<&str>,
    ) -> CoreResult<FoldedAttachment> {
        let clean_name = name.trim().to_string();
        if clean_name.is_empty()
            || clean_name.starts_with('.')
            || clean_name.contains('/')
            || clean_name.contains('\\')
        {
            return Err(CoreError::BadRequest(format!(
                "invalid attachment filename: {clean_name}"
            )));
        }
        let board = self.resolve_board(board_ref).await?;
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
        let (actor_id, _, _, seen) = self.build_actor_payload(profile).await;

        let payload = json!({
            "id": att_id,
            "blake3_hash": blake3_hex,
            "name": clean_name,
            "type": mime_type,
            "size": orig_size,
            "uploadedBy": actor_id,
            "blob_key_hex": blob_key_hex,
            "blob_nonce_hex": blob_nonce_hex,
        });
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    "attachment.added".into(),
                    payload,
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;

        self.storage
            .get_attachment(&board.board_id, &att_id)?
            .ok_or_else(|| CoreError::Internal("uploaded attachment missing".into()))
    }

    pub async fn download_attachment(
        &self,
        board_ref: &str,
        attachment_id: &str,
    ) -> CoreResult<(FoldedAttachment, Vec<u8>)> {
        let board = self.resolve_board(board_ref).await?;
        let att = self
            .storage
            .get_attachment(&board.board_id, attachment_id)?
            .ok_or_else(|| CoreError::NotFound(format!("attachment not found: {attachment_id}")))?;
        let hash_raw = hex::decode(&att.blake3_hash)
            .map_err(|e| CoreError::Internal(format!("invalid blake3 hex: {e}")))?;
        let hash_arr: [u8; 32] = hash_raw
            .try_into()
            .map_err(|_| CoreError::Internal("invalid blake3 hash length".into()))?;

        let peers: Vec<PublicKey> = self
            .storage
            .list_peers(Some(&board.board_id))?
            .into_iter()
            .filter_map(|p| {
                let boot = PeerBootstrap {
                    endpoint_id: p.endpoint_id.clone(),
                    relay_url: p.relay_url.clone(),
                    direct_addrs: p.direct_addrs.clone(),
                };
                self.network.add_peer_bootstrap(&boot).ok()
            })
            .collect();
        let stored = self.network.get_blob(hash_arr, &peers).await?;

        let plaintext = match (&att.blob_key_hex, &att.blob_nonce_hex) {
            (Some(k_hex), Some(n_hex)) => {
                let kb = hex::decode(k_hex)
                    .map_err(|e| CoreError::Internal(format!("invalid blob key: {e}")))?;
                let nb = hex::decode(n_hex)
                    .map_err(|e| CoreError::Internal(format!("invalid blob nonce: {e}")))?;
                let key: [u8; 32] = kb
                    .try_into()
                    .map_err(|_| CoreError::Internal("invalid blob key len".into()))?;
                let nonce: [u8; 24] = nb
                    .try_into()
                    .map_err(|_| CoreError::Internal("invalid blob nonce len".into()))?;
                atlify_board_identity::decrypt_blob(&key, &nonce, &stored)?
            }
            _ => stored,
        };
        Ok((att, plaintext))
    }

    // -------------------------------------------------------------------------
    // Distributed Tasks (Optimistic + Strict Majority-Quorum Consensus)
    // -------------------------------------------------------------------------

    pub async fn create_task(
        &self,
        board_ref: &str,
        input: TaskCreateInput,
    ) -> CoreResult<FoldedMessage> {
        let channel = normalize_channel(&input.channel)?;
        let board = self.resolve_board(board_ref).await?;
        for dep in &input.needs {
            let dep_id = strip_msg_hash(dep);
            let m = self
                .storage
                .get_message(&board.board_id, dep_id)?
                .ok_or_else(|| {
                    CoreError::NotFound(format!("dependency task not found: {dep_id}"))
                })?;
            if m.task.is_none() {
                return Err(CoreError::BadRequest(format!(
                    "dependency {dep_id} is not a task"
                )));
            }
        }

        let (_, _, by, seen) = self.build_actor_payload(input.profile.as_deref()).await;
        let resolved_atts = self.resolve_attachment_refs(&board.board_id, &input.attachments)?;
        let clean_needs: Vec<String> = input
            .needs
            .iter()
            .map(|s| strip_msg_hash(s).to_string())
            .collect();
        let all_deps_done = clean_needs.iter().all(|dep_id| {
            self.storage
                .get_message(&board.board_id, dep_id)
                .ok()
                .flatten()
                .and_then(|m| m.task)
                .map(|t| t.state == "completed")
                .unwrap_or(false)
        });

        let post_payload = json!({
            "channel": channel,
            "text": input.text,
            "labels": input.labels,
            "attachments": resolved_atts,
            "by": by,
        });
        let (evs, _) = self
            .commit_events(
                &board.board_id,
                vec![
                    ("actor.seen".into(), seen, input.profile.clone(), None),
                    (
                        "message.posted".into(),
                        post_payload,
                        input.profile.clone(),
                        None,
                    ),
                ],
            )
            .await?;
        let msg_id = message_id_from_event_id(&evs[1].id);
        let mut task_events = vec![(
            "task.created".into(),
            json!({
                "id": msg_id,
                "needs": clean_needs,
                "for": input.assigned_for,
                "by": by,
            }),
            input.profile.clone(),
            None,
        )];
        if !clean_needs.is_empty() && all_deps_done {
            task_events.push((
                "task.ready".into(),
                json!({ "id": msg_id, "by": by }),
                input.profile.clone(),
                None,
            ));
        }
        self.commit_events(&board.board_id, task_events).await?;

        if input.claim {
            let claimed = self
                .claim_task(
                    &board.board_id,
                    &msg_id,
                    input.lease_s,
                    input.profile.as_deref(),
                )
                .await?;
            return Ok(claimed.task);
        }

        self.storage
            .get_message(&board.board_id, &msg_id)?
            .ok_or_else(|| CoreError::Internal("created task missing".into()))
    }

    pub async fn list_tasks(
        &self,
        board_ref: &str,
        channel: Option<&str>,
        state_filter: Option<&str>,
        label_filter: Option<(&str, Option<&str>)>,
    ) -> CoreResult<Vec<FoldedMessage>> {
        let board = self.resolve_board(board_ref).await?;
        let now_ms = HlcClock::now_ms() as i64;
        let want = state_filter.unwrap_or("open");
        let mut out = Vec::new();
        for mut m in self.storage.get_messages(&board.board_id)? {
            if m.deleted || m.task.is_none() {
                continue;
            }
            if let Some(ch) = channel {
                let norm = ch.trim_start_matches('#');
                if let Some(prefix) = norm.strip_suffix('/') {
                    if m.channel != prefix && !m.channel.starts_with(norm) {
                        continue;
                    }
                } else if m.channel != norm {
                    continue;
                }
            }
            if let Some((lk, lv)) = label_filter
                && !m
                    .labels
                    .get(lk)
                    .map(|v| lv.is_none_or(|want_v| v == want_v))
                    .unwrap_or(false)
            {
                continue;
            }
            let st = effective_task_state(&m, now_ms).unwrap_or_default();
            if let Some(t) = m.task.as_mut() {
                t.state = st.clone();
            }
            let matched = match want {
                "all" => true,
                "open" => matches!(st.as_str(), "waiting" | "ready" | "claimed" | "blocked"),
                other => st == other,
            };
            if matched {
                out.push(m);
            }
        }
        out.sort_by_key(|m| m.topo_rank);
        Ok(out)
    }

    pub async fn claim_task(
        &self,
        board_ref: &str,
        task_id: &str,
        lease_s: Option<u64>,
        profile: Option<&str>,
    ) -> CoreResult<TaskClaimResult> {
        let board = self.resolve_board(board_ref).await?;
        let id = strip_msg_hash(task_id);
        let msg = self
            .storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("task not found: {id}")))?;
        let task = msg
            .task
            .as_ref()
            .ok_or_else(|| CoreError::BadRequest(format!("{id} is not a task")))?;
        let now_ms = HlcClock::now_ms() as i64;
        let state_now = effective_task_state(&msg, now_ms).unwrap_or_default();
        if state_now != "ready" {
            return Err(CoreError::Conflict(format!(
                "task {id} is {state_now}, cannot claim"
            )));
        }

        let (actor_id, _, by, seen) = self.build_actor_payload(profile).await;
        let mut raw_tok = [0u8; 24];
        rand::rngs::OsRng.fill_bytes(&mut raw_tok);
        let token = format!("clm_{}", hex::encode(raw_tok));
        let token_hash = sha256_hex(token.as_bytes());
        let lease_ms = lease_s.unwrap_or(900).clamp(30, 3600) as i64 * 1000;
        let until_ms = now_ms + lease_ms;
        let until_iso = ms_to_iso(until_ms);

        let next_epoch = if self.task_mode == TaskConsistencyMode::Strict {
            let Some(ep) = self.network.endpoint() else {
                return Err(CoreError::QuorumUnavailable(
                    "strict task mode requires networking enabled".into(),
                ));
            };
            let peers = self.quorum_peers.read().await.clone();
            let res = run_quorum_command(
                ep,
                &self.storage,
                &board.board_id,
                &peers,
                QuorumCommand::Claim {
                    task_id: id.to_string(),
                    actor: actor_id.clone(),
                    token_hash: token_hash.clone(),
                    until_ms,
                    until_iso: until_iso.clone(),
                },
                now_ms,
            )
            .await?;
            res.epoch
        } else {
            task.epoch + 1
        };

        let mut evs = vec![("actor.seen".into(), seen, profile.map(str::to_string), None)];
        // If previous lease expired in storage, emit task.expired first so fold transitions claimed -> ready cleanly
        if task.state == "claimed" && state_now == "ready" {
            evs.push((
                "task.expired".into(),
                json!({ "id": id, "epoch": task.epoch, "by": by }),
                profile.map(str::to_string),
                None,
            ));
        }
        evs.push((
            "task.claimed".into(),
            json!({
                "id": id,
                "epoch": next_epoch,
                "until": until_iso,
                "token": token_hash,
                "by": by,
            }),
            profile.map(str::to_string),
            None,
        ));
        self.commit_events(&board.board_id, evs).await?;
        let updated = self
            .storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("task not found: {id}")))?;
        Ok(TaskClaimResult {
            task: updated,
            epoch: next_epoch,
            token,
            until: until_iso,
        })
    }

    pub async fn renew_task(
        &self,
        board_ref: &str,
        task_id: &str,
        lease_s: Option<u64>,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let board = self.resolve_board(board_ref).await?;
        let id = strip_msg_hash(task_id);
        let msg = self
            .storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("task not found: {id}")))?;
        let task = msg
            .task
            .as_ref()
            .ok_or_else(|| CoreError::BadRequest(format!("{id} is not a task")))?;
        if task.state != "claimed" {
            return Err(CoreError::Conflict("task is not claimed".into()));
        }
        let now_ms = HlcClock::now_ms() as i64;
        let lease_ms = lease_s.unwrap_or(900).clamp(30, 3600) as i64 * 1000;
        let until_iso = ms_to_iso(now_ms + lease_ms);
        let (_, _, by, seen) = self.build_actor_payload(profile).await;
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    "task.renewed".into(),
                    json!({ "id": id, "epoch": task.epoch, "until": until_iso, "by": by }),
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;
        self.storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("task not found: {id}")))
    }

    pub async fn release_task(
        &self,
        board_ref: &str,
        task_id: &str,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let board = self.resolve_board(board_ref).await?;
        let id = strip_msg_hash(task_id);
        let msg = self
            .storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("task not found: {id}")))?;
        let task = msg
            .task
            .as_ref()
            .ok_or_else(|| CoreError::BadRequest(format!("{id} is not a task")))?;
        if task.state != "claimed" {
            return Err(CoreError::Conflict("task is not claimed".into()));
        }
        let (_, _, by, seen) = self.build_actor_payload(profile).await;
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    "task.released".into(),
                    json!({ "id": id, "epoch": task.epoch, "by": by }),
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;
        self.storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("task not found: {id}")))
    }

    pub async fn complete_task(
        &self,
        board_ref: &str,
        task_id: &str,
        result: Option<String>,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let board = self.resolve_board(board_ref).await?;
        let id = strip_msg_hash(task_id);
        let msg = self
            .storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("task not found: {id}")))?;
        let task = msg
            .task
            .as_ref()
            .ok_or_else(|| CoreError::BadRequest(format!("{id} is not a task")))?;
        if task.state != "claimed" {
            return Err(CoreError::Conflict(
                "task must be claimed before completing".into(),
            ));
        }
        let (actor_id, _, by, seen) = self.build_actor_payload(profile).await;
        if self.task_mode == TaskConsistencyMode::Strict
            && let Some(ep) = self.network.endpoint()
        {
            let peers = self.quorum_peers.read().await.clone();
            let tok_hash = task
                .claim
                .as_ref()
                .map(|c| c.token_hash.clone())
                .unwrap_or_default();
            let _ = run_quorum_command(
                ep,
                &self.storage,
                &board.board_id,
                &peers,
                QuorumCommand::Settle {
                    task_id: id.to_string(),
                    actor: actor_id,
                    epoch: task.epoch,
                    token_hash: tok_hash,
                    outcome: "completed".into(),
                },
                HlcClock::now_ms() as i64,
            )
            .await?;
        }

        let mut evs = vec![
            ("actor.seen".into(), seen, profile.map(str::to_string), None),
            (
                "task.completed".into(),
                json!({ "id": id, "epoch": task.epoch, "result": result, "by": by }),
                profile.map(str::to_string),
                None,
            ),
        ];

        // Automatically emit `task.ready` for dependent waiting tasks whose prerequisites are all completed!
        let all_msgs = self.storage.get_messages(&board.board_id)?;
        let by_id: HashMap<&str, &FoldedMessage> =
            all_msgs.iter().map(|m| (m.msg_id.as_str(), m)).collect();
        for m in &all_msgs {
            if let Some(t) = &m.task
                && t.state == "waiting"
                && t.needs.iter().any(|dep| dep == id)
                && t.needs.iter().all(|dep| {
                    dep == id
                        || by_id
                            .get(dep.as_str())
                            .and_then(|d| d.task.as_ref())
                            .map(|dt| dt.state == "completed")
                            .unwrap_or(false)
                })
            {
                evs.push((
                    "task.ready".into(),
                    json!({ "id": m.msg_id, "thread": m.thread_key, "by": by }),
                    profile.map(str::to_string),
                    None,
                ));
            }
        }

        self.commit_events(&board.board_id, evs).await?;
        self.storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("task not found: {id}")))
    }

    pub async fn fail_task(
        &self,
        board_ref: &str,
        task_id: &str,
        reason: String,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let board = self.resolve_board(board_ref).await?;
        let id = strip_msg_hash(task_id);
        let msg = self
            .storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("task not found: {id}")))?;
        let task = msg
            .task
            .as_ref()
            .ok_or_else(|| CoreError::BadRequest(format!("{id} is not a task")))?;
        if task.state != "claimed" {
            return Err(CoreError::Conflict(
                "task must be claimed before failing".into(),
            ));
        }
        let (_, _, by, seen) = self.build_actor_payload(profile).await;
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    "task.failed".into(),
                    json!({ "id": id, "epoch": task.epoch, "reason": reason, "by": by }),
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;
        self.storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("task not found: {id}")))
    }

    pub async fn block_task(
        &self,
        board_ref: &str,
        task_id: &str,
        reason: String,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let board = self.resolve_board(board_ref).await?;
        let id = strip_msg_hash(task_id);
        let (_, _, by, seen) = self.build_actor_payload(profile).await;
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    "task.blocked".into(),
                    json!({ "id": id, "reason": reason, "by": by }),
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;
        self.storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("task not found: {id}")))
    }

    pub async fn unblock_task(
        &self,
        board_ref: &str,
        task_id: &str,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let board = self.resolve_board(board_ref).await?;
        let id = strip_msg_hash(task_id);
        let (_, _, by, seen) = self.build_actor_payload(profile).await;
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    "task.unblocked".into(),
                    json!({ "id": id, "by": by }),
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;
        self.storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("task not found: {id}")))
    }

    pub async fn assign_task(
        &self,
        board_ref: &str,
        task_id: &str,
        assigned_for: Option<String>,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let board = self.resolve_board(board_ref).await?;
        let id = strip_msg_hash(task_id);
        let msg = self
            .storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("task not found: {id}")))?;
        if msg.task.is_none() {
            return Err(CoreError::BadRequest(format!("{id} is not a task")));
        }
        let clean_for = assigned_for
            .map(|s| s.trim().trim_start_matches('@').to_string())
            .filter(|s| !s.is_empty());
        let (_, _, by, seen) = self.build_actor_payload(profile).await;
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    "task.assigned".into(),
                    json!({ "id": id, "for": clean_for, "by": by }),
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;
        self.storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("task not found: {id}")))
    }

    pub async fn reopen_task(
        &self,
        board_ref: &str,
        task_id: &str,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let board = self.resolve_board(board_ref).await?;
        let id = strip_msg_hash(task_id);
        let (_, _, by, seen) = self.build_actor_payload(profile).await;
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    "task.reopened".into(),
                    json!({ "id": id, "by": by }),
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;
        self.storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("task not found: {id}")))
    }

    pub async fn cancel_task(
        &self,
        board_ref: &str,
        task_id: &str,
        reason: String,
        profile: Option<&str>,
    ) -> CoreResult<FoldedMessage> {
        let board = self.resolve_board(board_ref).await?;
        let id = strip_msg_hash(task_id);
        let (_, _, by, seen) = self.build_actor_payload(profile).await;
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    "task.canceled".into(),
                    json!({ "id": id, "reason": reason, "by": by }),
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;
        self.storage
            .get_message(&board.board_id, id)?
            .ok_or_else(|| CoreError::NotFound(format!("task not found: {id}")))
    }

    // -------------------------------------------------------------------------
    // Grants, Inbox, Follows, Schedules, Watchers
    // -------------------------------------------------------------------------

    pub async fn list_grants(&self, board_ref: &str) -> CoreResult<Vec<StoredGrantRule>> {
        let board = self.resolve_board(board_ref).await?;
        Ok(self.storage.get_grants(&board.board_id)?)
    }

    pub async fn create_grant(
        &self,
        board_ref: &str,
        principals: Vec<Value>,
        can: BTreeMap<String, Value>,
        profile: Option<&str>,
    ) -> CoreResult<StoredGrantRule> {
        let board = self.resolve_board(board_ref).await?;
        let id = format!("grt_{}", uuid::Uuid::new_v4().simple());
        let (actor_id, _, _, seen) = self.build_actor_payload(profile).await;
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    "grant.created".into(),
                    json!({
                        "id": id,
                        "principals": principals,
                        "can": can,
                        "by": actor_id,
                    }),
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;
        self.storage
            .get_grants(&board.board_id)?
            .into_iter()
            .find(|g| g.id == id)
            .ok_or_else(|| CoreError::Internal("created grant missing".into()))
    }

    pub async fn revoke_grant(
        &self,
        board_ref: &str,
        grant_id: &str,
        profile: Option<&str>,
    ) -> CoreResult<()> {
        let board = self.resolve_board(board_ref).await?;
        self.commit_events(
            &board.board_id,
            vec![(
                "grant.revoked".into(),
                json!({ "id": grant_id }),
                profile.map(str::to_string),
                None,
            )],
        )
        .await?;
        Ok(())
    }

    fn load_inbox_state(&self, board_id: &str) -> InboxState {
        let key = format!("inbox_state:{board_id}");
        self.storage
            .get_meta(&key)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<InboxState>(&s).ok())
            .unwrap_or_default()
    }

    fn save_inbox_state(&self, board_id: &str, state: &InboxState) -> CoreResult<()> {
        let key = format!("inbox_state:{board_id}");
        let encoded =
            serde_json::to_string(state).map_err(|e| CoreError::Internal(e.to_string()))?;
        self.storage.set_meta(&key, &encoded)?;
        let seq = self.storage.max_local_seq(board_id).unwrap_or(0);
        self.emit_update(board_id, "inbox", seq);
        Ok(())
    }

    pub async fn follow(&self, board_ref: &str, target: &str) -> CoreResult<InboxState> {
        let board = self.resolve_board(board_ref).await?;
        let mut st = self.load_inbox_state(&board.board_id);
        let clean = strip_msg_hash(target);
        if clean.starts_with("msg_") {
            st.followed_threads.insert(clean.to_string());
        } else {
            st.followed_channels
                .insert(target.trim_start_matches('#').to_string());
        }
        self.save_inbox_state(&board.board_id, &st)?;
        Ok(st)
    }

    pub async fn unfollow(&self, board_ref: &str, target: &str) -> CoreResult<InboxState> {
        let board = self.resolve_board(board_ref).await?;
        let mut st = self.load_inbox_state(&board.board_id);
        let clean = strip_msg_hash(target);
        st.followed_threads.remove(clean);
        st.followed_channels.remove(target.trim_start_matches('#'));
        self.save_inbox_state(&board.board_id, &st)?;
        Ok(st)
    }

    pub async fn mark_inbox(
        &self,
        board_ref: &str,
        thread_id: &str,
        read: bool,
    ) -> CoreResult<InboxState> {
        let board = self.resolve_board(board_ref).await?;
        let mut st = self.load_inbox_state(&board.board_id);
        let tid = strip_msg_hash(thread_id).to_string();
        if read {
            let max_seq = self.storage.max_local_seq(&board.board_id)?;
            st.read_seq.insert(tid, max_seq);
        } else {
            st.read_seq.remove(&tid);
        }
        self.save_inbox_state(&board.board_id, &st)?;
        Ok(st)
    }

    pub async fn compute_inbox(&self, board_id: &str) -> CoreResult<Vec<InboxItem>> {
        let state = self.load_inbox_state(board_id);
        let handle = self.identity_handle().await.to_lowercase();
        let mention_needle = format!("@{handle}");
        let actors = self.storage.get_actors(board_id)?;
        let msgs = self.storage.get_messages(board_id)?;
        let now_ms = HlcClock::now_ms() as i64;

        let mut threads: HashMap<String, Vec<FoldedMessage>> = HashMap::new();
        for m in msgs {
            if m.deleted {
                continue;
            }
            let tid = m.re.clone().unwrap_or_else(|| m.msg_id.clone());
            threads.entry(tid).or_default().push(m);
        }

        let mut items = Vec::new();
        for (tid, mut group) in threads {
            if state.removed_threads.contains(&tid) {
                continue;
            }
            group.sort_by_key(|m| m.topo_rank);
            let Some(latest) = group.last() else { continue };
            let channel = latest.channel.clone();

            let mentioned = group
                .iter()
                .any(|m| m.text.to_lowercase().contains(&mention_needle));
            let followed_thread = state.followed_threads.contains(&tid);
            let followed_channel = state.followed_channels.iter().any(|c| {
                if let Some(p) = c.strip_suffix('/') {
                    channel == p || channel.starts_with(c)
                } else {
                    channel == *c
                }
            });
            let is_task_ready = group.iter().any(|m| {
                m.task
                    .as_ref()
                    .map(|t| matches!(t.state.as_str(), "ready" | "blocked"))
                    .unwrap_or(false)
            });

            let reason = if mentioned {
                "mention"
            } else if followed_thread {
                "following thread"
            } else if followed_channel {
                "following channel"
            } else if is_task_ready {
                "open task"
            } else {
                continue;
            };

            let read_at = state.read_seq.get(&tid).copied().unwrap_or(0);
            let unread = latest.local_seq > read_at;
            let snoozed = state
                .snoozed_until_ms
                .get(&tid)
                .copied()
                .filter(|&t| t > now_ms);

            items.push(InboxItem {
                thread_id: tid,
                channel,
                reason: reason.to_string(),
                unread,
                snoozed_until_ms: snoozed,
                latest_msg_id: latest.msg_id.clone(),
                latest_text: latest.text.clone(),
                latest_by: display_actor(&latest.by_actor, &actors),
                updated_at: latest.created_at.clone(),
            });
        }
        items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(items)
    }

    pub async fn create_schedule(
        &self,
        board_ref: &str,
        channel: &str,
        text: String,
        delay_s: u64,
        profile: Option<&str>,
    ) -> CoreResult<Value> {
        let ch = normalize_channel(channel)?;
        let board = self.resolve_board(board_ref).await?;
        let sid = format!("sch_{}", uuid::Uuid::new_v4().simple());
        let next_ms = HlcClock::now_ms() as i64 + (delay_s as i64 * 1000);
        let (_, _, by, seen) = self.build_actor_payload(profile).await;
        let sched = json!({
            "id": sid,
            "channel": ch,
            "text": text,
            "state": "pending",
            "next": ms_to_iso(next_ms),
            "next_ms": next_ms,
            "sent": 0,
            "by": by,
            "profile": profile,
        });
        self.commit_events(
            &board.board_id,
            vec![
                ("actor.seen".into(), seen, profile.map(str::to_string), None),
                (
                    "schedule.created".into(),
                    sched.clone(),
                    profile.map(str::to_string),
                    None,
                ),
            ],
        )
        .await?;
        Ok(sched)
    }

    pub async fn cancel_schedule(&self, board_ref: &str, schedule_id: &str) -> CoreResult<()> {
        let board = self.resolve_board(board_ref).await?;
        self.commit_events(
            &board.board_id,
            vec![(
                "schedule.canceled".into(),
                json!({ "id": schedule_id, "canceled": crate::types::now_iso() }),
                None,
                None,
            )],
        )
        .await?;
        Ok(())
    }

    async fn fire_due_schedules(&self) {
        let now_ms = HlcClock::now_ms() as i64;
        let Ok(boards) = self.storage.list_boards() else {
            return;
        };
        for b in boards {
            if b.blind_replica {
                continue;
            }
            let Ok(scheds) = self.storage.get_schedules(&b.board_id) else {
                continue;
            };
            for s in scheds {
                if s.get("state").and_then(|v| v.as_str()) != Some("pending") {
                    continue;
                }
                let due = s
                    .get("next_ms")
                    .and_then(|v| v.as_i64())
                    .map(|ms| ms <= now_ms)
                    .unwrap_or(false);
                if !due {
                    continue;
                }
                let (Some(sid), Some(ch), Some(text)) = (
                    s.get("id").and_then(|v| v.as_str()),
                    s.get("channel").and_then(|v| v.as_str()),
                    s.get("text").and_then(|v| v.as_str()),
                ) else {
                    continue;
                };
                let prof = s
                    .get("profile")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let _ = self
                    .post(
                        &b.board_id,
                        PostInput {
                            channel: ch.to_string(),
                            text: text.to_string(),
                            labels: BTreeMap::new(),
                            attachments: vec![],
                            profile: prof.clone(),
                            client_id: Some(format!("schedule:{sid}:1")),
                        },
                    )
                    .await;
                let _ = self
                    .commit_events(
                        &b.board_id,
                        vec![(
                            "schedule.fired".into(),
                            json!({
                                "id": sid,
                                "sent": 1,
                                "next": Value::Null,
                                "last": crate::types::now_iso(),
                                "state": "done",
                            }),
                            prof,
                            None,
                        )],
                    )
                    .await;
            }
        }
    }

    pub fn upsert_watcher(&self, rec: &LocalWatcherRecord) -> CoreResult<()> {
        Ok(self.storage.upsert_watcher(rec)?)
    }

    pub fn list_watchers(&self, board_id: &str) -> CoreResult<Vec<LocalWatcherRecord>> {
        Ok(self.storage.list_watchers(board_id)?)
    }

    pub fn enqueue_watcher_match(&self, m: &WatcherMatchRecord) -> CoreResult<bool> {
        Ok(self.storage.enqueue_watcher_match(m)?)
    }

    pub fn lease_watcher_matches(
        &self,
        board_id: &str,
        owner: &str,
        limit: usize,
        lease_ms: i64,
    ) -> CoreResult<Vec<WatcherMatchRecord>> {
        let now_ms = HlcClock::now_ms() as i64;
        Ok(self
            .storage
            .lease_watcher_matches(board_id, owner, limit, now_ms, lease_ms)?)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ack_watcher_match(
        &self,
        board_id: &str,
        owner: &str,
        match_id: &str,
        lease_id: &str,
        error: Option<&str>,
        skip: bool,
    ) -> CoreResult<()> {
        let now_ms = HlcClock::now_ms() as i64;
        Ok(self
            .storage
            .ack_watcher_match(board_id, owner, match_id, lease_id, error, skip, now_ms)?)
    }

    // -------------------------------------------------------------------------
    // Full Reactive Snapshot for GPUI Desktop Inspector & HTTP Clients
    // -------------------------------------------------------------------------

    pub async fn board_snapshot(&self, board_ref: &str) -> CoreResult<BoardSnapshot> {
        let board = self.resolve_board(board_ref).await?;
        let bid = &board.board_id;
        let now_ms = HlcClock::now_ms() as i64;
        let mut messages = self.storage.get_messages(bid)?;
        for m in &mut messages {
            if let Some(st) = effective_task_state(m, now_ms)
                && let Some(t) = m.task.as_mut()
            {
                t.state = st;
            }
        }
        let inbox = self.compute_inbox(bid).await?;
        let inbox_state = self.load_inbox_state(bid);
        let members = self.storage.get_members(bid)?;
        let workspace_boards: Vec<BoardInfo> = self
            .storage
            .list_boards()?
            .into_iter()
            .filter(|b| !is_dm_board_id(&b.board_id))
            .collect();
        let direct_messages = self.list_direct_messages(&members).await?;
        let agent_policies = self.list_agent_policies(bid).await.unwrap_or_default();
        Ok(BoardSnapshot {
            board: board.clone(),
            me: self.whoami().await,
            boards: workspace_boards,
            direct_messages,
            agent_policies,
            channels: self.storage.get_channels(bid)?,
            messages,
            actors: self.storage.get_actors(bid)?,
            attachments: self.storage.list_attachments(bid)?,
            grants: self.storage.get_grants(bid)?,
            members,
            peers: self.storage.list_peers(Some(bid))?,
            typing: self.list_typing(bid).await?,
            schedules: self.storage.get_schedules(bid)?,
            inbox,
            inbox_state,
            stats: self.storage.board_sync_stats(bid)?,
            recent_events: self.storage.get_feed_events_last(bid, 50)?,
        })
    }
}

pub fn normalize_channel(raw: &str) -> CoreResult<String> {
    let trimmed = raw.trim().trim_start_matches('#').trim_matches('/');
    if trimmed.is_empty() {
        return Err(CoreError::BadRequest("channel name cannot be empty".into()));
    }
    let lower = trimmed.to_ascii_lowercase();
    if !lower
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '/' | '.'))
    {
        return Err(CoreError::BadRequest(format!(
            "invalid channel name: {raw}"
        )));
    }
    Ok(lower)
}

pub fn strip_msg_hash(raw: &str) -> &str {
    raw.trim().trim_start_matches('#')
}

pub fn format_actors_list(actors: &[FoldedActor]) -> Vec<String> {
    actors
        .iter()
        .map(|a| display_actor(&a.id, actors))
        .collect()
}

fn merge_sync_results(first: Vec<SyncResult>, second: Vec<SyncResult>) -> Vec<SyncResult> {
    let mut by_peer: BTreeMap<String, SyncResult> = BTreeMap::new();
    for r in first.into_iter().chain(second) {
        by_peer
            .entry(r.peer_endpoint.clone())
            .and_modify(|existing| {
                existing.sent += r.sent;
                existing.received += r.received;
                existing.quarantined += r.quarantined;
            })
            .or_insert(r);
    }
    by_peer.into_values().collect()
}
