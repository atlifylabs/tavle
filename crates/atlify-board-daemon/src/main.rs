mod ipc;
mod state;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use clap::{Parser, ValueEnum};
use iroh::PublicKey;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, RwLock, broadcast};
use tracing::info;

use atlify_board_identity::{IdentityKind, PeerBootstrap, load_or_create_identity};
use atlify_board_network::{NetworkConfig, NetworkDiscoveryMode, NetworkNode, NetworkRelayMode};
use atlify_board_protocol::HlcClock;
use atlify_board_storage::Storage;
use atlify_board_sync::{QuorumProtocolHandler, SyncProtocolHandler};

use crate::ipc::{DAEMON_VERSION, build_ipc_router};
use crate::state::{DaemonState, TaskConsistencyMode, spawn_background_tasks};

#[derive(Debug, Clone, ValueEnum)]
enum CliDiscovery {
    Public,
    LocalOnly,
}

#[derive(Debug, Clone, ValueEnum)]
enum CliTaskMode {
    Optimistic,
    Strict,
}

#[derive(Debug, Parser)]
#[command(
    name = "atlify-board-daemon",
    version,
    about = "atlify-board decentralized Iroh P2P daemon"
)]
struct Args {
    /// Directory where SQLite database, blobs, and daemon metadata live
    #[arg(long, default_value = "./.atlify-board")]
    storage: PathBuf,

    /// Path to identity directory or file
    #[arg(long)]
    identity: Option<PathBuf>,

    /// Human-readable default handle when creating a new identity
    #[arg(long)]
    handle: Option<String>,

    /// Unix domain socket path for local IPC (Unix only)
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Optional localhost HTTP IPC listen address (e.g., 127.0.0.1:0 or 127.0.0.1:4190)
    #[arg(long)]
    http: Option<String>,

    /// IPC bearer token (auto-generated if omitted)
    #[arg(long)]
    ipc_token: Option<String>,

    /// Enable Iroh P2P networking (false = Mode 1 local-only air-gapped)
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    network: bool,

    /// Relay mode: default, disabled, or a custom https:// relay URL
    #[arg(long, default_value = "default")]
    relay: String,

    /// Peer discovery mode: public (n0 DNS/Pkarr) or local-only (static tickets/LAN only)
    #[arg(long, value_enum, default_value = "public")]
    discovery: CliDiscovery,

    /// UDP bind port for Iroh QUIC endpoint (0 = ephemeral)
    #[arg(long, default_value_t = 0)]
    bind_port: u16,

    /// Run as an optional persistent replica peer
    #[arg(long, default_value_t = false)]
    replica: bool,

    /// Run as a blind persistent replica storing ciphertext envelopes without decryption keys
    #[arg(long, default_value_t = false)]
    blind: bool,

    /// Task lease consistency mode: optimistic or strict
    #[arg(long, value_enum, default_value = "optimistic")]
    task_mode: CliTaskMode,

    /// Quorum peer EndpointIds for strict task mode (repeatable)
    #[arg(long = "quorum-peer")]
    quorum_peers: Vec<String>,

    /// Emit a single JSON readiness line to stdout once listeners are bound
    #[arg(long, default_value_t = false)]
    ready_stdout: bool,
}

fn default_username() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "me".into())
}

fn main() -> anyhow::Result<()> {
    let handle = std::thread::Builder::new()
        .name("atlify-board-daemon-main".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(8 * 1024 * 1024)
                .build()?;
            rt.block_on(async_main())
        })?;
    match handle.join() {
        Ok(res) => res,
        Err(panic_payload) => std::panic::resume_unwind(panic_payload),
    }
}

async fn async_main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,atlify-board=info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let args = Args::parse();
    std::fs::create_dir_all(&args.storage)?;
    let storage_dir = std::fs::canonicalize(&args.storage).unwrap_or(args.storage.clone());
    let identity_path = args
        .identity
        .unwrap_or_else(|| storage_dir.join("identity"));
    let handle = args.handle.unwrap_or_else(default_username);

    let local_identity =
        load_or_create_identity(&identity_path, &handle, IdentityKind::Human, None)?;
    let identity_kp = Arc::new(local_identity.keypair.clone());
    let iroh_sk = local_identity.iroh_secret_key();

    let storage = Arc::new(Storage::open(&storage_dir.join("atlify-board.db"))?);
    let (board_events_tx, _) = broadcast::channel(512);
    let (typing_tx, _) = broadcast::channel(256);
    let (shutdown_tx, _) = broadcast::channel(8);

    let relay_mode = match args.relay.as_str() {
        "default" => NetworkRelayMode::Default,
        "disabled" | "none" | "off" => NetworkRelayMode::Disabled,
        custom => NetworkRelayMode::Custom(custom.to_string()),
    };
    let discovery = match args.discovery {
        CliDiscovery::Public => NetworkDiscoveryMode::Public,
        CliDiscovery::LocalOnly => NetworkDiscoveryMode::LocalOnly,
    };

    let net_config = NetworkConfig {
        enabled: args.network,
        relay_mode,
        discovery,
        bind_port: args.bind_port,
        blobs_dir: storage_dir.join("blobs"),
    };

    let sync_handler = SyncProtocolHandler {
        storage: storage.clone(),
        identity: identity_kp.clone(),
        board_events_tx: board_events_tx.clone(),
    };
    let quorum_handler = QuorumProtocolHandler {
        storage: storage.clone(),
    };

    let network = NetworkNode::start(
        net_config,
        iroh_sk,
        Some(sync_handler),
        Some(quorum_handler),
    )
    .await?;

    // Rehydrate persisted boards and peers into MemoryLookup & gossip topics on restart!
    if let Ok(boards) = storage.list_boards() {
        for b in boards {
            let peers = storage.list_peers(Some(&b.board_id)).unwrap_or_default();
            let mut eps = Vec::new();
            for p in peers {
                let boot = PeerBootstrap {
                    endpoint_id: p.endpoint_id,
                    relay_url: p.relay_url,
                    direct_addrs: p.direct_addrs,
                };
                if let Ok(ep) = network.add_peer_bootstrap(&boot) {
                    eps.push(ep);
                }
            }
            let _ = network.ensure_board_topic(&b.board_id, eps).await;
        }
    }

    let mut parsed_quorum: Vec<PublicKey> = Vec::new();
    for raw in &args.quorum_peers {
        if let Ok(pk) = raw.parse::<PublicKey>() {
            parsed_quorum.push(pk);
        }
    }

    let ipc_token = args.ipc_token.unwrap_or_else(|| {
        let mut bytes = [0u8; 24];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
        hex::encode(bytes)
    });

    let clock = HlcClock::new(local_identity.keypair.public_key_hex());
    let state = Arc::new(DaemonState {
        storage_dir: storage_dir.clone(),
        identity: RwLock::new(local_identity.clone()),
        storage: storage.clone(),
        network: network.clone(),
        clock,
        board_events_tx,
        typing_tx,
        typing: RwLock::new(HashMap::new()),
        board_locks: Mutex::new(HashMap::new()),
        ipc_token: ipc_token.clone(),
        task_mode: match args.task_mode {
            CliTaskMode::Optimistic => TaskConsistencyMode::Optimistic,
            CliTaskMode::Strict => TaskConsistencyMode::Strict,
        },
        quorum_peers: RwLock::new(parsed_quorum),
        replica: args.replica,
        blind: args.blind,
        shutdown_tx: shutdown_tx.clone(),
        shutting_down: AtomicBool::new(false),
    });

    spawn_background_tasks(state.clone());

    let app = build_ipc_router(state.clone());

    // Bind Unix Domain Socket on Unix platforms
    #[cfg(unix)]
    let socket_path = {
        let sock = args
            .socket
            .unwrap_or_else(|| storage_dir.join("daemon.sock"));
        if sock.exists() {
            let _ = std::fs::remove_file(&sock);
        }
        let listener = tokio::net::UnixListener::bind(&sock)?;
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
        }
        let uds_app = app.clone();
        let mut uds_shutdown = shutdown_tx.subscribe();
        tokio::spawn(async move {
            let _ = axum::serve(listener, uds_app)
                .with_graceful_shutdown(async move {
                    let _ = uds_shutdown.recv().await;
                })
                .await;
        });
        Some(sock)
    };
    #[cfg(not(unix))]
    let socket_path: Option<PathBuf> = None;

    // Always bind authenticated localhost TCP HTTP fallback alongside Unix socket (and as primary on Windows)
    let http_addr_str = Some(args.http.unwrap_or_else(|| "127.0.0.1:0".into()));
    let mut bound_http_url: Option<String> = None;
    if let Some(addr_str) = http_addr_str {
        let listener = TcpListener::bind(&addr_str).await?;
        let local_addr: SocketAddr = listener.local_addr()?;
        bound_http_url = Some(format!("http://{local_addr}"));
        let tcp_app = app.clone();
        let mut tcp_shutdown = shutdown_tx.subscribe();
        tokio::spawn(async move {
            let _ = axum::serve(listener, tcp_app)
                .with_graceful_shutdown(async move {
                    let _ = tcp_shutdown.recv().await;
                })
                .await;
        });
    }

    let meta = json!({
        "ready": true,
        "version": DAEMON_VERSION,
        "protocol_version": 1,
        "pid": std::process::id(),
        "storage": storage_dir,
        "socket": socket_path,
        "http_url": bound_http_url,
        "ipc_token": ipc_token,
        "handle": local_identity.handle,
        "pubkey": local_identity.keypair.public_key_hex(),
        "principal_id": local_identity.principal_id(),
        "endpoint_id": network.endpoint_id().map(|e| e.to_string()),
        "bootstrap": network.local_bootstrap(),
    });

    let meta_path = storage_dir.join("daemon.json");
    std::fs::write(&meta_path, serde_json::to_string_pretty(&meta)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&meta_path, std::fs::Permissions::from_mode(0o600));
    }

    if args.ready_stdout {
        println!("{}", serde_json::to_string(&meta)?);
    }

    info!(
        "atlify-board-daemon v{} ready (pid={}, endpoint={:?}, http={:?}, socket={:?})",
        DAEMON_VERSION,
        std::process::id(),
        network.endpoint_id().map(|e| e.to_string()),
        bound_http_url,
        socket_path
    );

    // Wait for SIGINT, SIGTERM, or /v1/shutdown
    let mut main_shutdown = shutdown_tx.subscribe();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate_signal() => {}
        _ = main_shutdown.recv() => {}
    }

    let _ = shutdown_tx.send(());
    network.shutdown().await;
    let _ = std::fs::remove_file(&meta_path);
    #[cfg(unix)]
    if let Some(sock) = socket_path {
        let _ = std::fs::remove_file(sock);
    }
    Ok(())
}

#[cfg(unix)]
async fn terminate_signal() {
    if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        sig.recv().await;
    } else {
        std::future::pending::<()>().await;
    }
}

#[cfg(not(unix))]
async fn terminate_signal() {
    std::future::pending::<()>().await;
}
