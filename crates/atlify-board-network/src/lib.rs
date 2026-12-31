use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::StreamExt;
use iroh::{
    Endpoint, EndpointAddr, PublicKey, RelayMode, RelayUrl, SecretKey, TransportAddr,
    address_lookup::memory::MemoryLookup,
    endpoint::presets,
    protocol::{ProtocolHandler, Router},
};
use iroh_blobs::{BlobsProtocol, Hash, store::fs::FsStore};
use iroh_gossip::{Event as GossipEvent, Gossip, GossipReceiver, GossipSender, TopicId};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{RwLock, mpsc};
use tracing::{debug, warn};

use atlify_board_identity::PeerBootstrap;
use atlify_board_protocol::{WireEnvelope, canonical_cbor_bytes};

pub const ATLIFY_BOARD_SYNC_ALPN: &[u8] = b"/atlify-board/sync/1";
pub const ATLIFY_BOARD_QUORUM_ALPN: &[u8] = b"/atlify-board/quorum/1";

#[derive(Debug, Error)]
pub enum NetworkError {
    #[error("network is disabled (local-only mode)")]
    Disabled,
    #[error("iroh error: {0}")]
    Iroh(String),
    #[error("blob store error: {0}")]
    Blob(String),
    #[error("serialization error: {0}")]
    Serde(String),
    #[error("invalid address or endpoint id: {0}")]
    InvalidAddress(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkRelayMode {
    Default,
    Custom(String),
    Disabled,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkDiscoveryMode {
    /// Uses n0 public DNS/Pkarr discovery + static MemoryLookup.
    Public,
    /// Disables all public discovery; uses only static ticket addresses / MemoryLookup (zero external traffic).
    LocalOnly,
}

#[derive(Debug, Clone)]
pub struct NetworkConfig {
    pub enabled: bool,
    pub relay_mode: NetworkRelayMode,
    pub discovery: NetworkDiscoveryMode,
    pub bind_port: u16,
    pub blobs_dir: PathBuf,
}

impl NetworkConfig {
    pub fn local_only(blobs_dir: PathBuf) -> Self {
        Self {
            enabled: false,
            relay_mode: NetworkRelayMode::Disabled,
            discovery: NetworkDiscoveryMode::LocalOnly,
            bind_port: 0,
            blobs_dir,
        }
    }

    pub fn direct_p2p(blobs_dir: PathBuf) -> Self {
        Self {
            enabled: true,
            relay_mode: NetworkRelayMode::Disabled,
            discovery: NetworkDiscoveryMode::LocalOnly,
            bind_port: 0,
            blobs_dir,
        }
    }
}

/// CBOR payload exchanged on per-board `iroh-gossip` topics.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GossipPayload {
    EventEnvelope {
        board_id: String,
        envelope: WireEnvelope,
    },
    AnnounceHeads {
        board_id: String,
        heads: Vec<String>,
        sender_endpoint: String,
    },
    Typing {
        board_id: String,
        thread_id: String,
        channel: String,
        actor: serde_json::Value,
        status: Option<String>,
        expires_at_ms: i64,
    },
}

pub fn topic_id_for_board(board_id: &str) -> TopicId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"atlify-board:topic:v1\0");
    hasher.update(board_id.as_bytes());
    TopicId::from_bytes(*hasher.finalize().as_bytes())
}

pub struct OnlineNetwork {
    pub endpoint: Endpoint,
    pub memory_lookup: MemoryLookup,
    pub gossip: Gossip,
    pub blobs_protocol: BlobsProtocol,
    pub router: Router,
    gossip_senders: RwLock<HashMap<String, GossipSender>>,
    gossip_tx: mpsc::UnboundedSender<(PublicKey, GossipPayload)>,
}

pub struct NetworkNode {
    pub config: NetworkConfig,
    pub blobs: FsStore,
    pub online: Option<OnlineNetwork>,
    pub gossip_rx: RwLock<Option<mpsc::UnboundedReceiver<(PublicKey, GossipPayload)>>>,
}

impl NetworkNode {
    pub async fn start<S, Q>(
        config: NetworkConfig,
        iroh_secret_key: SecretKey,
        sync_handler: Option<S>,
        quorum_handler: Option<Q>,
    ) -> Result<Arc<Self>, NetworkError>
    where
        S: ProtocolHandler + 'static,
        Q: ProtocolHandler + 'static,
    {
        std::fs::create_dir_all(&config.blobs_dir)
            .map_err(|e| NetworkError::Blob(format!("failed to create blobs dir: {e}")))?;
        let blobs = FsStore::load(&config.blobs_dir)
            .await
            .map_err(|e| NetworkError::Blob(format!("failed to load FsStore: {e}")))?;

        let (gossip_tx, gossip_rx) = mpsc::unbounded_channel();

        if !config.enabled {
            return Ok(Arc::new(Self {
                config,
                blobs,
                online: None,
                gossip_rx: RwLock::new(Some(gossip_rx)),
            }));
        }

        let relay_mode = match &config.relay_mode {
            NetworkRelayMode::Default => RelayMode::Default,
            NetworkRelayMode::Disabled => RelayMode::Disabled,
            NetworkRelayMode::Custom(url_s) => {
                let url: RelayUrl = url_s
                    .parse()
                    .map_err(|e| NetworkError::InvalidAddress(format!("bad relay url: {e}")))?;
                RelayMode::Custom(url.into())
            }
        };

        let memory_lookup = MemoryLookup::new();
        let builder = match config.discovery {
            NetworkDiscoveryMode::Public => Endpoint::builder(presets::N0),
            NetworkDiscoveryMode::LocalOnly => Endpoint::builder(presets::Minimal),
        };
        let endpoint = builder
            .secret_key(iroh_secret_key)
            .address_lookup(memory_lookup.clone())
            .relay_mode(relay_mode.clone())
            .bind_addr(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, config.bind_port))
            .map_err(|e| NetworkError::Iroh(e.to_string()))?
            .bind()
            .await
            .map_err(|e| NetworkError::Iroh(e.to_string()))?;

        if !matches!(relay_mode, RelayMode::Disabled) {
            // Brief wait for relay connection when relays are enabled; never blocks forever if offline!
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(3), endpoint.online()).await;
        }

        let gossip = Gossip::builder().spawn(endpoint.clone());
        let blobs_protocol = BlobsProtocol::new(&blobs, None);

        let mut router_builder = Router::builder(endpoint.clone())
            .accept(iroh_gossip::ALPN, gossip.clone())
            .accept(iroh_blobs::ALPN, blobs_protocol.clone());

        if let Some(sh) = sync_handler {
            router_builder = router_builder.accept(ATLIFY_BOARD_SYNC_ALPN, sh);
        }
        if let Some(qh) = quorum_handler {
            router_builder = router_builder.accept(ATLIFY_BOARD_QUORUM_ALPN, qh);
        }

        let router = router_builder.spawn();

        Ok(Arc::new(Self {
            config,
            blobs,
            online: Some(OnlineNetwork {
                endpoint,
                memory_lookup,
                gossip,
                blobs_protocol,
                router,
                gossip_senders: RwLock::new(HashMap::new()),
                gossip_tx,
            }),
            gossip_rx: RwLock::new(Some(gossip_rx)),
        }))
    }

    pub async fn take_gossip_receiver(
        &self,
    ) -> Option<mpsc::UnboundedReceiver<(PublicKey, GossipPayload)>> {
        self.gossip_rx.write().await.take()
    }

    pub fn endpoint_id(&self) -> Option<PublicKey> {
        self.online.as_ref().map(|o| o.endpoint.id())
    }

    pub fn endpoint(&self) -> Option<&Endpoint> {
        self.online.as_ref().map(|o| &o.endpoint)
    }

    pub fn local_bootstrap(&self) -> Option<PeerBootstrap> {
        let online = self.online.as_ref()?;
        let addr = online.endpoint.addr();
        let mut relay_url = None;
        let mut direct_addrs = Vec::new();
        for item in addr.addrs {
            match item {
                TransportAddr::Relay(url) => relay_url = Some(url.to_string()),
                TransportAddr::Ip(sock) => direct_addrs.push(sock.to_string()),
                _ => {}
            }
        }
        // Ensure localhost address is present when direct_addrs has port info (important for local/LAN testing).
        let bound = online.endpoint.bound_sockets();
        for sock in bound {
            let s = sock.to_string();
            if !direct_addrs.contains(&s) {
                direct_addrs.push(s);
            }
            if sock.ip().is_unspecified() {
                let lo = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), sock.port()).to_string();
                if !direct_addrs.contains(&lo) {
                    direct_addrs.push(lo);
                }
            }
        }
        Some(PeerBootstrap {
            endpoint_id: addr.id.to_string(),
            relay_url,
            direct_addrs,
        })
    }

    pub fn add_peer_bootstrap(&self, peer: &PeerBootstrap) -> Result<PublicKey, NetworkError> {
        let pubkey: PublicKey = peer
            .endpoint_id
            .parse()
            .map_err(|e| NetworkError::InvalidAddress(format!("bad endpoint_id: {e}")))?;
        if let Some(online) = &self.online {
            if pubkey == online.endpoint.id() {
                return Ok(pubkey);
            }
            let mut addr = EndpointAddr::new(pubkey);
            if let Some(r) = &peer.relay_url
                && let Ok(url) = r.parse::<RelayUrl>()
            {
                addr = addr.with_relay_url(url);
            }
            for raw in &peer.direct_addrs {
                if let Ok(sock) = raw.parse::<SocketAddr>()
                    && !sock.ip().is_unspecified()
                {
                    addr = addr.with_ip_addr(sock);
                }
            }
            online.memory_lookup.add_endpoint_info(addr);
        }
        Ok(pubkey)
    }

    /// Subscribe to the `iroh-gossip` topic for `board_id` (non-blocking join; does not fail when offline!).
    pub async fn ensure_board_topic(
        &self,
        board_id: &str,
        bootstrap_peers: Vec<PublicKey>,
    ) -> Result<(), NetworkError> {
        let Some(online) = &self.online else {
            return Ok(());
        };
        let own_id = online.endpoint.id();
        let peers: Vec<PublicKey> = bootstrap_peers
            .into_iter()
            .filter(|p| *p != own_id)
            .collect();

        if let Some(sender) = online.gossip_senders.read().await.get(board_id).cloned() {
            if !peers.is_empty() {
                let _ = sender.join_peers(peers).await;
            }
            return Ok(());
        }

        let topic = topic_id_for_board(board_id);
        let topic_handle = online
            .gossip
            .subscribe(topic, peers)
            .await
            .map_err(|e| NetworkError::Iroh(format!("gossip subscribe failed: {e}")))?;
        let (sender, receiver) = topic_handle.split();
        online
            .gossip_senders
            .write()
            .await
            .insert(board_id.to_string(), sender);

        let tx = online.gossip_tx.clone();
        let bid = board_id.to_string();
        tokio::spawn(async move {
            gossip_receive_loop(bid, receiver, tx).await;
        });

        Ok(())
    }

    pub async fn broadcast_gossip(
        &self,
        board_id: &str,
        payload: &GossipPayload,
    ) -> Result<(), NetworkError> {
        let Some(online) = &self.online else {
            return Ok(());
        };
        let sender = online.gossip_senders.read().await.get(board_id).cloned();
        let Some(sender) = sender else {
            return Ok(());
        };
        let bytes = canonical_cbor_bytes(payload).map_err(NetworkError::Serde)?;
        sender
            .broadcast(Bytes::from(bytes))
            .await
            .map_err(|e| NetworkError::Iroh(format!("gossip broadcast failed: {e}")))?;
        Ok(())
    }

    /// Store content-addressed bytes in the local `iroh-blobs` `FsStore` and return the 32-byte BLAKE3 hash.
    pub async fn put_blob(&self, data: Vec<u8>) -> Result<[u8; 32], NetworkError> {
        let outcome = self
            .blobs
            .blobs()
            .add_bytes(Bytes::from(data))
            .await
            .map_err(|e| NetworkError::Blob(format!("add_bytes failed: {e}")))?;
        let hash = outcome.hash;
        // Persist a named tag so the blob is pinned across restarts.
        let tag_name = format!("ob_{}", hex::encode(hash.as_bytes()));
        let _ = self.blobs.tags().set(tag_name, hash).await;
        Ok(*hash.as_bytes())
    }

    pub async fn has_blob(&self, hash_bytes: [u8; 32]) -> Result<bool, NetworkError> {
        let hash = Hash::from_bytes(hash_bytes);
        self.blobs
            .blobs()
            .has(hash)
            .await
            .map_err(|e| NetworkError::Blob(format!("has failed: {e}")))
    }

    /// Retrieve blob bytes locally, or download via `iroh-blobs` verified streaming from `peers`.
    pub async fn get_blob(
        &self,
        hash_bytes: [u8; 32],
        peers: &[PublicKey],
    ) -> Result<Vec<u8>, NetworkError> {
        let hash = Hash::from_bytes(hash_bytes);
        let exists = self
            .blobs
            .blobs()
            .has(hash)
            .await
            .map_err(|e| NetworkError::Blob(format!("has failed: {e}")))?;
        if !exists {
            let online = self.online.as_ref().ok_or(NetworkError::Disabled)?;
            let own_id = online.endpoint.id();
            let remote_peers: Vec<PublicKey> =
                peers.iter().copied().filter(|p| *p != own_id).collect();
            if remote_peers.is_empty() {
                return Err(NetworkError::Blob(
                    "blob not found locally and no remote peers available".into(),
                ));
            }
            let downloader = self.blobs.downloader(&online.endpoint);
            downloader
                .download(hash, remote_peers)
                .await
                .map_err(|e| NetworkError::Blob(format!("iroh-blobs download failed: {e}")))?;
            let tag_name = format!("ob_{}", hex::encode(hash_bytes));
            let _ = self.blobs.tags().set(tag_name, hash).await;
        }
        let bytes = self
            .blobs
            .blobs()
            .get_bytes(hash)
            .await
            .map_err(|e| NetworkError::Blob(format!("get_bytes failed: {e}")))?;
        Ok(bytes.to_vec())
    }

    pub async fn shutdown(&self) {
        if let Some(online) = &self.online {
            let _ = online.router.shutdown().await;
        } else {
            let _ = self.blobs.shutdown().await;
        }
    }
}

async fn gossip_receive_loop(
    board_id: String,
    mut receiver: GossipReceiver,
    tx: mpsc::UnboundedSender<(PublicKey, GossipPayload)>,
) {
    while let Some(item) = receiver.next().await {
        match item {
            Ok(GossipEvent::Received(msg)) => {
                match ciborium::from_reader::<GossipPayload, _>(msg.content.as_ref()) {
                    Ok(payload) => {
                        let _ = tx.send((msg.delivered_from, payload));
                    }
                    Err(e) => {
                        debug!("ignoring malformed gossip frame on board {board_id}: {e}");
                    }
                }
            }
            Ok(GossipEvent::NeighborUp(peer)) => {
                debug!("gossip neighbor up on {board_id}: {peer}");
            }
            Ok(GossipEvent::NeighborDown(peer)) => {
                debug!("gossip neighbor down on {board_id}: {peer}");
            }
            Ok(GossipEvent::Lagged) => {
                warn!("gossip receiver lagged on {board_id}; anti-entropy sync will catch up");
            }
            Ok(_) => {}
            Err(e) => {
                debug!("gossip stream ended on {board_id}: {e}");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::protocol::AcceptError;

    #[derive(Debug, Clone)]
    struct NoopHandler;
    impl ProtocolHandler for NoopHandler {
        async fn accept(&self, _conn: iroh::endpoint::Connection) -> Result<(), AcceptError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn two_iroh_nodes_transfer_blobs_and_gossip_offline_on_localhost() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();

        let sk_a = SecretKey::from_bytes(&rand::random::<[u8; 32]>());
        let sk_b = SecretKey::from_bytes(&rand::random::<[u8; 32]>());

        let node_a = NetworkNode::start(
            NetworkConfig::direct_p2p(dir_a.path().join("blobs")),
            sk_a,
            Some(NoopHandler),
            Some(NoopHandler),
        )
        .await
        .unwrap();

        let node_b = NetworkNode::start(
            NetworkConfig::direct_p2p(dir_b.path().join("blobs")),
            sk_b,
            Some(NoopHandler),
            Some(NoopHandler),
        )
        .await
        .unwrap();

        let boot_a = node_a.local_bootstrap().unwrap();
        let boot_b = node_b.local_bootstrap().unwrap();
        let id_a = node_b.add_peer_bootstrap(&boot_a).unwrap();
        let id_b = node_a.add_peer_bootstrap(&boot_b).unwrap();

        // Test verified BLAKE3 blob transfer from A to B via iroh-blobs over direct QUIC!
        let payload = b"hello content-addressed iroh-blobs over QUIC!".to_vec();
        let hash = node_a.put_blob(payload.clone()).await.unwrap();
        assert!(!node_b.has_blob(hash).await.unwrap());
        let downloaded = node_b.get_blob(hash, &[id_a]).await.unwrap();
        assert_eq!(downloaded, payload);
        assert!(node_b.has_blob(hash).await.unwrap());

        // Test iroh-gossip topic pub/sub between A and B!
        let mut rx_b = node_b.take_gossip_receiver().await.unwrap();
        node_a
            .ensure_board_topic("brd_test", vec![id_b])
            .await
            .unwrap();
        node_b
            .ensure_board_topic("brd_test", vec![id_a])
            .await
            .unwrap();

        // Give gossip neighbor handshake a brief moment, then broadcast
        let msg = GossipPayload::AnnounceHeads {
            board_id: "brd_test".into(),
            heads: vec!["ev_1234".into()],
            sender_endpoint: id_a.to_string(),
        };
        let mut received = false;
        for _ in 0..10 {
            let _ = node_a.broadcast_gossip("brd_test", &msg).await;
            if let Ok(Some((_from, GossipPayload::AnnounceHeads { heads, .. }))) =
                tokio::time::timeout(std::time::Duration::from_millis(300), rx_b.recv()).await
            {
                assert_eq!(heads, vec!["ev_1234".to_string()]);
                received = true;
                break;
            }
        }
        assert!(
            received,
            "expected node_b to receive gossip head announcement"
        );

        node_a.shutdown().await;
        node_b.shutdown().await;
    }
}
