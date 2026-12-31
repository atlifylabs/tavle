use std::collections::BTreeMap;
use std::fmt;
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod format;
mod watch;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use atlify_board_core::{
    BoardEngine, NodeClient, NodeConfig, NodeServerMeta, PostInput, ReplyInput,
    TaskConsistencyMode, TaskCreateInput, display_actor, serve_node,
};
use atlify_board_identity::{DelegationKind, PeerBootstrap};
use atlify_board_network::{NetworkDiscoveryMode, NetworkRelayMode};

use crate::format::{
    build_digest, collect_agent_summaries, compact_message, compact_thread_detail,
    compact_thread_summary,
};
use crate::watch::ListenArgs;

/// Port selector supporting explicit port numbers (`4100`, `0` for OS-ephemeral)
/// or `auto` (picks the first available port starting at `4100`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortSpec {
    Auto,
    Port(u16),
}

impl PortSpec {
    fn resolve_bind_port(self) -> u16 {
        match self {
            Self::Port(p) => p,
            Self::Auto => {
                for p in 4100..4200 {
                    if StdTcpListener::bind(("127.0.0.1", p)).is_ok() {
                        return p;
                    }
                }
                0
            }
        }
    }
}

impl FromStr for PortSpec {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed.eq_ignore_ascii_case("auto") {
            Ok(Self::Auto)
        } else {
            trimmed.parse::<u16>().map(Self::Port).map_err(|_| {
                format!("invalid port '{s}': expected a port number (0-65535) or 'auto'")
            })
        }
    }
}

impl fmt::Display for PortSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Port(p) => write!(f, "{p}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum EnvShell {
    Posix,
    Powershell,
    Cmd,
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

fn powershell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn format_env_line(shell: EnvShell, key: &str, value: &str) -> String {
    match shell {
        EnvShell::Posix => format!("export {key}={}", shell_single_quote(value)),
        EnvShell::Powershell => format!("$env:{key} = {}", powershell_single_quote(value)),
        EnvShell::Cmd => format!("set \"{key}={}\"", value.replace('"', "\"\"")),
    }
}

struct DetachStartSpec<'a> {
    storage: &'a Path,
    board: Option<&'a str>,
    port: PortSpec,
    handle: Option<&'a str>,
    relay: Option<&'a str>,
    discovery: Option<&'a str>,
    task_mode: &'a str,
    quorum_peers: &'a [String],
    replica: bool,
    blind: bool,
    no_network: bool,
}

#[cfg(windows)]
fn spawn_detached_windows(cmd: &mut StdCommand) -> std::io::Result<std::process::Child> {
    use std::ffi::c_void;
    use std::os::windows::process::CommandExt;

    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6; // -10i32 as u32
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5; // -11i32 as u32
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4; // -12i32 as u32
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
        fn GetHandleInformation(h_object: *mut c_void, lpdw_flags: *mut u32) -> i32;
        fn SetHandleInformation(h_object: *mut c_void, dw_mask: u32, dw_flags: u32) -> i32;
    }

    cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);

    // Prevent the detached background child from inheriting the parent's stdout/stderr
    // pipe handles; otherwise callers capturing `atlify-board start --detach` output block
    // forever waiting for EOF on pipes kept open by the background daemon.
    let mut saved: [(*mut c_void, u32); 3] = [(std::ptr::null_mut(), 0); 3];
    for (slot, std_id) in
        saved
            .iter_mut()
            .zip([STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE])
    {
        unsafe {
            let h = GetStdHandle(std_id);
            if !h.is_null() && h != INVALID_HANDLE_VALUE {
                let mut flags: u32 = 0;
                if GetHandleInformation(h, &mut flags) != 0 && (flags & HANDLE_FLAG_INHERIT) != 0 {
                    SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
                    *slot = (h, flags);
                }
            }
        }
    }

    let spawn_res = cmd.spawn();

    for (h, flags) in saved {
        if !h.is_null() {
            unsafe {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, flags & HANDLE_FLAG_INHERIT);
            }
        }
    }

    spawn_res
}

async fn spawn_detached_node(spec: &DetachStartSpec<'_>) -> Result<(NodeServerMeta, PathBuf)> {
    std::fs::create_dir_all(spec.storage)?;
    let log_path = spec.storage.join("node.log");
    let log_out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("open {}", log_path.display()))?;
    let log_err = log_out.try_clone()?;

    let exe = std::env::current_exe().context("resolve current atlify-board executable")?;
    let mut cmd = StdCommand::new(exe);
    cmd.arg("--storage").arg(spec.storage);
    if let Some(b) = spec.board {
        cmd.arg("--board").arg(b);
    }
    cmd.arg("start")
        .arg("--port")
        .arg(spec.port.to_string())
        .arg("--task-mode")
        .arg(spec.task_mode);
    if let Some(h) = spec.handle {
        cmd.arg("--handle").arg(h);
    }
    if let Some(r) = spec.relay {
        cmd.arg("--relay").arg(r);
    }
    if let Some(d) = spec.discovery {
        cmd.arg("--discovery").arg(d);
    }
    for qp in spec.quorum_peers {
        cmd.arg("--quorum-peer").arg(qp);
    }
    if spec.replica {
        cmd.arg("--replica");
    }
    if spec.blind {
        cmd.arg("--blind");
    }
    if spec.no_network {
        cmd.arg("--no-network");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err));

    #[cfg(unix)]
    let mut child = {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        cmd.spawn().context("spawn detached atlify-board node")?
    };

    #[cfg(windows)]
    let mut child = spawn_detached_windows(&mut cmd).context("spawn detached atlify-board node")?;

    #[cfg(not(any(unix, windows)))]
    let mut child = cmd.spawn().context("spawn detached atlify-board node")?;
    let child_pid = child.id();
    let deadline = Instant::now() + Duration::from_secs(25);

    loop {
        if let Some(status) = child.try_wait()? {
            let tail = std::fs::read_to_string(&log_path)
                .ok()
                .map(|s| {
                    let lines: Vec<&str> = s.lines().collect();
                    lines[lines.len().saturating_sub(20)..].join("\n")
                })
                .unwrap_or_default();
            bail!(
                "detached atlify-board node exited early ({status}). See {}:\n{tail}",
                log_path.display()
            );
        }
        if let Some((_, meta)) = NodeClient::probe_storage(spec.storage).await
            && meta.pid == child_pid
        {
            return Ok((meta, log_path));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            bail!(
                "timed out waiting for detached atlify-board node (pid {child_pid}) to become ready; see {}",
                log_path.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn print_start_banner(meta: &NodeServerMeta, detached_log: Option<&Path>) {
    if detached_log.is_some() {
        println!("atlify-board node started in background (pid {})", meta.pid);
    } else {
        println!("atlify-board running (100% pure-Rust Iroh P2P node)");
    }
    println!("  Board:       {} ({})", meta.board_name, meta.board_id);
    println!("  Identity:    {} ({})", meta.handle, meta.principal);
    if let Some(ep) = &meta.endpoint_id {
        println!("  Iroh Node:   {ep}");
    }
    println!("  HTTP API:    {}", meta.http_url);
    println!("  Storage:     {}", meta.storage);
    if let Some(log) = detached_log {
        println!("  Log:         {}", log.display());
        println!(
            "\nExport env:         eval \"$(atlify-board --storage {} env)\"",
            meta.storage
        );
        println!(
            "Stop node:          atlify-board --storage {} stop",
            meta.storage
        );
    } else {
        println!(
            "\nLaunch desktop UI:  atlify-board-ui --storage {}",
            meta.storage
        );
        println!(
            "Post a message:     atlify-board --storage {} post general \"Hello P2P!\"",
            meta.storage
        );
        println!("\nPress Ctrl+C to stop.");
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CliConfigFile {
    handle: Option<String>,
    board: Option<String>,
    relay: Option<String>,
    discovery: Option<String>,
    network: Option<bool>,
    task_mode: Option<String>,
}

fn load_cli_config(storage: &Path) -> CliConfigFile {
    let path = storage.join("config.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_cli_config(storage: &Path, cfg: &CliConfigFile) -> Result<()> {
    std::fs::create_dir_all(storage)?;
    let path = storage.join("config.json");
    std::fs::write(path, serde_json::to_vec_pretty(cfg)?)?;
    Ok(())
}

#[derive(Parser)]
#[command(
    name = "atlify-board",
    version,
    about = "Decentralized, peer-to-peer, local-first collaborative board for humans and AI agents powered by Iroh"
)]
struct Cli {
    /// Local storage directory
    #[arg(
        long,
        global = true,
        env = "ATLIFY_BOARD_STORAGE",
        default_value = "./.atlify-board"
    )]
    storage: PathBuf,

    /// Target board name or board ID
    #[arg(long, global = true, env = "ATLIFY_BOARD_ID")]
    board: Option<String>,

    /// Connect to a running node HTTP URL instead of opening storage directly
    #[arg(long, global = true, env = "ATLIFY_BOARD_URL")]
    url: Option<String>,

    /// Bearer auth token for --url
    #[arg(long, global = true, env = "ATLIFY_BOARD_TOKEN")]
    token: Option<String>,

    /// Act as an attributed agent/profile (e.g. `agy/architect` -> `agy/architect via alice`)
    #[arg(long = "as", global = true, env = "ATLIFY_BOARD_PROFILE")]
    profile: Option<String>,

    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Initialize local Ed25519 identity, storage, and default board
    Init {
        #[arg(long)]
        handle: Option<String>,
        #[arg(long)]
        public: bool,
        #[arg(long)]
        no_network: bool,
    },
    /// Start the decentralized Iroh P2P node and local HTTP/SSE API server
    Start {
        /// HTTP port to bind (`auto` picks first free port from 4100; `0` picks an ephemeral port)
        #[arg(long, default_value = "auto")]
        port: PortSpec,
        /// Start the node in the background, wait until healthy, and exit
        #[arg(long)]
        detach: bool,
        #[arg(long)]
        handle: Option<String>,
        #[arg(long)]
        relay: Option<String>,
        #[arg(long)]
        discovery: Option<String>,
        #[arg(long, default_value = "optimistic")]
        task_mode: String,
        #[arg(long = "quorum-peer")]
        quorum_peers: Vec<String>,
        #[arg(long)]
        replica: bool,
        #[arg(long)]
        blind: bool,
        #[arg(long)]
        no_network: bool,
        /// Internal: preserve bearer auth token across seamless auto-update restarts
        #[arg(long, env = "ATLIFY_BOARD_NODE_TOKEN", hide = true)]
        auth_token: Option<String>,
    },
    /// Check, stage, or apply signed atlify-board updates (or sign release manifests)
    Update {
        /// Only check whether an update is available without downloading or applying
        #[arg(long)]
        check: bool,
        /// Download and verify the update into staging without swapping live binaries
        #[arg(long)]
        stage_only: bool,
        /// Release channel (`stable`, `beta`, `canary`)
        #[arg(long, env = "ATLIFY_BOARD_UPDATE_CHANNEL")]
        channel: Option<String>,
        /// Override signed manifest URL
        #[arg(long, env = "ATLIFY_BOARD_UPDATE_URL")]
        manifest_url: Option<String>,
        #[command(subcommand)]
        sub: Option<UpdateCmd>,
    },
    /// Gracefully stop a running atlify-board node
    Stop,
    /// Show running node status, identity, endpoints, and boards
    Status,
    /// Print shell environment exports (or JSON) for ATLIFY_BOARD_URL, ATLIFY_BOARD_TOKEN, ATLIFY_BOARD_ID
    Env {
        /// Shell syntax for non-JSON output (`posix`, `powershell`, or `cmd`)
        #[arg(long, value_enum, default_value = "posix")]
        shell: EnvShell,
    },
    /// Show a compact board overview (channels, agents, active tasks, and recent threads)
    Digest {
        /// Maximum number of recent threads to include
        #[arg(long, default_value_t = 10)]
        recent: usize,
        /// Restrict digest to a single channel
        #[arg(long)]
        channel: Option<String>,
    },
    /// Run diagnostics on SQLite integrity, identity, peers, and DAG heads
    Doctor,
    /// Show active identity and node capabilities
    Whoami,
    /// Create a new board
    Create {
        name: String,
        #[arg(long)]
        public: bool,
    },
    /// Generate a signed ab1_... peer invitation ticket
    Invite {
        #[arg(long)]
        expires: Option<u64>,
    },
    /// Join a board from a signed ab1_... invitation ticket (auto-initializes storage if needed)
    Join {
        ticket: String,
        #[arg(long)]
        blind: bool,
        /// Local peer handle to initialize if storage does not exist yet
        #[arg(long)]
        handle: Option<String>,
        /// Start the P2P HTTP/SSE node on the joined board right after joining
        #[arg(long)]
        start: bool,
        /// Start the joined node detached in the background (implies --start)
        #[arg(long)]
        detach: bool,
        /// HTTP port when used with --start or --detach (`auto` or port number)
        #[arg(long, default_value = "auto")]
        port: PortSpec,
        #[arg(long)]
        relay: Option<String>,
        #[arg(long)]
        discovery: Option<String>,
        #[arg(long)]
        no_network: bool,
    },
    /// List or register P2P peers
    Peers {
        #[arg(long)]
        add: Option<String>,
        #[arg(long = "addr")]
        addrs: Vec<String>,
        #[arg(long)]
        relay: Option<String>,
        #[arg(long)]
        quorum: bool,
    },
    /// Trigger immediate anti-entropy P2P sync
    Sync,
    /// Revoke a member pubkey and rotate the board encryption epoch
    Revoke { pubkey: String },
    /// Manage local Ed25519 identity (show, delegate, backup, rotate)
    Identity {
        #[command(subcommand)]
        sub: IdentityCmd,
    },
    /// Export signed board events to a portable JSON archive
    Export {
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Import and verify a portable JSON archive
    Import { file: PathBuf },
    /// Launch the native GPUI desktop Inspector UI
    Ui {
        #[arg(long)]
        dark: bool,
    },
    /// Manage channels (list, create, rename)
    Channels {
        #[command(subcommand)]
        sub: Option<ChannelsCmd>,
    },
    /// Post a new thread in a channel
    Post {
        channel: String,
        text: String,
        #[arg(long = "label")]
        labels: Vec<String>,
        #[arg(long = "attach")]
        attach: Vec<PathBuf>,
    },
    /// Reply to an existing message/thread
    Reply {
        message_id: String,
        text: String,
        #[arg(long = "label")]
        labels: Vec<String>,
        #[arg(long = "attach")]
        attach: Vec<PathBuf>,
    },
    /// Read a channel's threads, a specific thread (#msg_...), or global activity
    Read {
        target: Option<String>,
        #[arg(long)]
        text: Option<String>,
        #[arg(long)]
        label: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Emit compact JSON stripping bulky internal fields (context-window friendly)
        #[arg(long)]
        compact: bool,
    },
    /// Full-text search across messages
    Search {
        query: String,
        #[arg(long)]
        channel: Option<String>,
    },
    /// Edit a message's text
    Edit { message_id: String, text: String },
    /// Delete a message (tombstone)
    Delete { message_id: String },
    /// Toggle an emoji reaction on a message
    React { message_id: String, emoji: String },
    /// Set or unset labels on a message
    Label {
        message_id: String,
        pairs: Vec<String>,
        #[arg(long = "unset")]
        unset: Vec<String>,
    },
    /// Broadcast a live typing indicator in a thread
    Typing {
        message_id: String,
        status: Option<String>,
    },
    /// Download and decrypt an attachment over iroh-blobs
    Download {
        attachment_id: String,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// List or manage distributed tasks
    Tasks {
        /// Optional channel filter when listing tasks (ignored if a subcommand is given)
        #[arg(value_name = "CHANNEL")]
        channel: Option<String>,
        #[arg(long, default_value = "open")]
        state: String,
        #[arg(long)]
        label: Option<String>,
        /// Emit compact JSON stripping bulky internal fields (context-window friendly)
        #[arg(long)]
        compact: bool,
        #[command(subcommand)]
        sub: Option<TasksCmd>,
    },
    /// Manage personal inbox & follows
    Inbox {
        #[command(subcommand)]
        sub: Option<InboxCmd>,
    },
    /// Manage board grants
    Grants {
        #[command(subcommand)]
        sub: Option<GrantsCmd>,
    },
    /// Inspect or configure per-agent RBAC roles and channel scopes
    Agents {
        #[command(subcommand)]
        sub: Option<AgentsCmd>,
    },
    /// Schedule a message for delayed delivery
    Schedule {
        channel: String,
        text: String,
        #[arg(long, default_value_t = 60)]
        delay: u64,
    },
    /// List, open, read, or send private Direct Messages (peer E2EE or local agent DMs)
    Dm {
        #[command(subcommand)]
        sub: Option<DmCmd>,
    },
    /// Stream live events (messages, mentions, DMs, task assignments) from the node
    Listen {
        #[command(flatten)]
        args: ListenArgs,
    },
    /// Block until the next matching event arrives, emit it, and exit (ideal for agents/scripts)
    Wait {
        #[command(flatten)]
        args: ListenArgs,
    },
}

#[derive(Subcommand)]
enum UpdateCmd {
    /// Show current version, install layout, staged update, and auto-update status
    Status,
    /// Sign a release manifest.json using Ed25519 key in ATLIFY_BOARD_RELEASE_SIGNING_KEY
    Sign {
        /// Path to manifest.json to sign
        #[arg(long)]
        manifest: PathBuf,
        /// Path to write hex Ed25519 signature (defaults to <manifest>.sig)
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum IdentityCmd {
    Show,
    Delegate {
        #[arg(long)]
        profile: String,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        expires: Option<u64>,
    },
    Backup {
        #[arg(long)]
        passphrase: String,
    },
    Rotate,
}

#[derive(Subcommand)]
enum ChannelsCmd {
    List,
    Create { name: String },
    Rename { from: String, to: String },
}

#[derive(Subcommand)]
enum TasksCmd {
    Create {
        channel: String,
        text: String,
        /// Optional assignee handle or agent (e.g. `alice/agy/architect` or `bob`)
        #[arg(long = "for", alias = "assign")]
        assigned_for: Option<String>,
        #[arg(long = "label")]
        labels: Vec<String>,
        #[arg(long = "needs")]
        needs: Vec<String>,
        #[arg(long = "attach")]
        attach: Vec<PathBuf>,
        #[arg(long)]
        claim: bool,
        #[arg(long)]
        lease: Option<u64>,
    },
    Claim {
        id: String,
        #[arg(long)]
        lease: Option<u64>,
    },
    Renew {
        id: String,
        #[arg(long)]
        lease: Option<u64>,
    },
    Release {
        id: String,
    },
    Complete {
        id: String,
        result: Option<String>,
    },
    Fail {
        id: String,
        reason: String,
    },
    Block {
        id: String,
        reason: String,
    },
    Unblock {
        id: String,
    },
    Assign {
        id: String,
        /// Target handle/agent (omit to unassign)
        assignee: Option<String>,
    },
    Reopen {
        id: String,
    },
    Cancel {
        id: String,
        reason: String,
    },
}

#[derive(Subcommand)]
enum InboxCmd {
    List,
    Follow {
        target: String,
    },
    Unfollow {
        target: String,
    },
    Mark {
        thread_id: String,
        #[arg(long)]
        unread: bool,
    },
}

#[derive(Subcommand)]
enum GrantsCmd {
    List,
    Revoke { id: String },
}

#[derive(Subcommand)]
enum AgentsCmd {
    /// List all agents on this board with their effective roles and privileges
    List,
    /// Set one or more local agent roles (`read-only`, `contributor`, `manage`, `paused`) and optional channel scope
    Set {
        /// Single profile (with `--role`) or one/more `profile=role` specs (e.g. `agy/lead=manage agy/builder=contributor`)
        #[arg(required = true, num_args = 1..)]
        specs: Vec<String>,
        #[arg(long, default_value = "contributor")]
        role: String,
        /// Restrict agent(s) to specific channel(s); omit for `*` (all channels)
        #[arg(long = "channel")]
        channels: Vec<String>,
    },
    /// Immediately pause all writes from a local agent
    Pause { profile: String },
    /// Resume a paused local agent as `contributor` (or specify `--role`)
    Resume {
        profile: String,
        #[arg(long, default_value = "contributor")]
        role: String,
    },
    /// Remove a local pinned policy (agent falls back to host inheritance)
    Reset { profile: String },
}

#[derive(Subcommand)]
enum DmCmd {
    /// List all peer E2EE and local agent Direct Messages
    List,
    /// Open (or create) a Direct Message with a peer (handle/pubkey) or local agent profile
    Open {
        target: String,
        /// Force opening a 1-to-1 peer E2EE DM (otherwise auto-detected from board members)
        #[arg(long)]
        peer: bool,
        /// Optional display handle when opening a peer DM by raw Ed25519 pubkey
        #[arg(long)]
        handle: Option<String>,
    },
    /// Read messages in a Direct Message conversation (by handle/profile or dm_... ID)
    Read {
        target: String,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Send a message in a Direct Message conversation (auto-opens if needed)
    Send {
        target: String,
        text: String,
        /// Force opening a 1-to-1 peer E2EE DM if it does not exist yet
        #[arg(long)]
        peer: bool,
        #[arg(long = "attach")]
        attach: Vec<PathBuf>,
    },
}

pub(crate) enum BackendHandle {
    Remote(NodeClient),
    Local(Arc<BoardEngine>),
}

impl BackendHandle {
    async fn open(cli: &Cli, network_if_local: bool) -> Result<(Self, String)> {
        let cfg_file = load_cli_config(&cli.storage);
        if let Some(url) = &cli.url {
            let tok = cli
                .token
                .clone()
                .or_else(|| {
                    let meta_path = cli.storage.join("node.json");
                    std::fs::read_to_string(meta_path)
                        .ok()
                        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                        .and_then(|v| v["auth_token"].as_str().map(str::to_string))
                })
                .unwrap_or_default();
            let board = cli
                .board
                .clone()
                .or(cfg_file.board)
                .unwrap_or_else(|| "default".into());
            return Ok((Self::Remote(NodeClient::new(url, tok, &board)), board));
        }

        if let Some((client, meta)) = NodeClient::probe_storage(&cli.storage).await {
            let board = cli.board.clone().unwrap_or(meta.board_id);
            return Ok((Self::Remote(client), board));
        }

        let mut cfg = if network_if_local && cfg_file.network.unwrap_or(true) {
            NodeConfig::p2p(&cli.storage)
        } else {
            NodeConfig::local_only(&cli.storage)
        };
        cfg.handle = cfg_file.handle;
        cfg.default_board = cli
            .board
            .clone()
            .or(cfg_file.board)
            .or(Some("default".into()));
        apply_relay_discovery(
            &mut cfg,
            cfg_file.relay.as_deref(),
            cfg_file.discovery.as_deref(),
        );
        let engine = BoardEngine::open(cfg).await?;
        let board = cli
            .board
            .clone()
            .or_else(|| {
                engine
                    .list_boards()
                    .ok()
                    .and_then(|v| v.first().map(|b| b.board_id.clone()))
            })
            .unwrap_or_else(|| "default".into());
        Ok((Self::Local(engine), board))
    }

    async fn close(self) {
        if let Self::Local(eng) = self {
            eng.shutdown().await;
        }
    }
}

fn apply_relay_discovery(cfg: &mut NodeConfig, relay: Option<&str>, discovery: Option<&str>) {
    if let Some(r) = relay {
        cfg.relay = match r {
            "default" => NetworkRelayMode::Default,
            "disabled" | "none" | "off" => NetworkRelayMode::Disabled,
            other => NetworkRelayMode::Custom(other.to_string()),
        };
    }
    if let Some(d) = discovery {
        cfg.discovery = match d {
            "local-only" | "local" | "disabled" => NetworkDiscoveryMode::LocalOnly,
            _ => NetworkDiscoveryMode::Public,
        };
    }
}

fn parse_labels(raw: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for item in raw {
        let Some((k, v)) = item.split_once('=') else {
            bail!("label must be key=value, got: {item}");
        };
        map.insert(k.trim().to_string(), v.trim().to_string());
    }
    Ok(map)
}

fn guess_mime(path: &Path) -> &'static str {
    match path.extension().and_then(|s| s.to_str()).unwrap_or("") {
        "md" | "markdown" => "text/markdown",
        "txt" | "log" => "text/plain",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

async fn upload_files(
    handle: &BackendHandle,
    board: &str,
    files: &[PathBuf],
    profile: Option<&str>,
) -> Result<Vec<String>> {
    let mut ids = Vec::with_capacity(files.len());
    for p in files {
        let data = std::fs::read(p).with_context(|| format!("read attachment {}", p.display()))?;
        let name = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("attachment.bin")
            .to_string();
        let mime = guess_mime(p).to_string();
        let att = match handle {
            BackendHandle::Remote(c) => {
                c.upload_attachment(board, data, &name, &mime, profile)
                    .await?
            }
            BackendHandle::Local(e) => {
                e.upload_attachment(board, data, name, mime, profile)
                    .await?
            }
        };
        ids.push(att.id);
    }
    Ok(ids)
}

async fn find_existing_dm(handle: &BackendHandle, raw_target: &str) -> Result<Option<String>> {
    let clean = raw_target.trim().trim_start_matches('@');
    if clean.starts_with("dm_") {
        return Ok(Some(clean.to_string()));
    }
    let me = match handle {
        BackendHandle::Remote(c) => c.whoami().await?,
        BackendHandle::Local(e) => e.whoami().await,
    };
    let my_prefix = format!("{}/", me.handle.to_ascii_lowercase());
    let clean_low = clean.to_ascii_lowercase();
    let stripped = clean_low
        .strip_prefix(&my_prefix)
        .unwrap_or(&clean_low)
        .to_string();

    let dms = match handle {
        BackendHandle::Remote(c) => c.list_dms().await?,
        BackendHandle::Local(e) => e.list_direct_messages(&[]).await?,
    };
    for dm in dms {
        if dm.board_id.eq_ignore_ascii_case(clean)
            || dm.target_id.eq_ignore_ascii_case(clean)
            || dm.target_id.eq_ignore_ascii_case(&stripped)
            || dm.label.eq_ignore_ascii_case(clean)
            || dm.label.eq_ignore_ascii_case(&stripped)
        {
            return Ok(Some(dm.board_id));
        }
    }
    Ok(None)
}

async fn open_or_resolve_dm(
    handle: &BackendHandle,
    workspace_board: &str,
    raw_target: &str,
    force_peer: bool,
    peer_handle: Option<&str>,
) -> Result<atlify_board_storage::BoardInfo> {
    let clean = raw_target.trim().trim_start_matches('@');
    if clean.is_empty() {
        bail!("DM target is required");
    }
    if let Some(existing_id) = find_existing_dm(handle, clean).await? {
        let snap = match handle {
            BackendHandle::Remote(c) => c.snapshot(&existing_id).await?,
            BackendHandle::Local(e) => e.board_snapshot(&existing_id).await?,
        };
        return Ok(snap.board);
    }

    let me = match handle {
        BackendHandle::Remote(c) => c.whoami().await?,
        BackendHandle::Local(e) => e.whoami().await,
    };
    let my_prefix = format!("{}/", me.handle.to_ascii_lowercase());
    let clean_low = clean.to_ascii_lowercase();

    // Check if target matches a workspace peer (by handle or Ed25519 pubkey)
    let snap = match handle {
        BackendHandle::Remote(c) => c.snapshot(workspace_board).await.ok(),
        BackendHandle::Local(e) => e.board_snapshot(workspace_board).await.ok(),
    };
    if let Some(s) = &snap {
        for m in &s.members {
            let pk = m.get("pubkey").and_then(|v| v.as_str()).unwrap_or("");
            let h = m.get("handle").and_then(|v| v.as_str()).unwrap_or("");
            if pk.is_empty() || pk.eq_ignore_ascii_case(&me.pubkey) {
                continue;
            }
            if pk.eq_ignore_ascii_case(clean) || (!h.is_empty() && h.eq_ignore_ascii_case(clean)) {
                let b = match handle {
                    BackendHandle::Remote(c) => {
                        c.open_peer_dm(pk, peer_handle.or((!h.is_empty()).then_some(h)))
                            .await?
                    }
                    BackendHandle::Local(e) => {
                        e.open_peer_dm(pk, peer_handle.or((!h.is_empty()).then_some(h)))
                            .await?
                    }
                };
                return Ok(b);
            }
        }
    }

    if force_peer {
        let b = match handle {
            BackendHandle::Remote(c) => c.open_peer_dm(clean, peer_handle).await?,
            BackendHandle::Local(e) => e.open_peer_dm(clean, peer_handle).await?,
        };
        return Ok(b);
    }

    // Otherwise open a local-only E2EE agent DM (strip leading `<my_handle>/` if owner-qualified)
    let agent_profile = if clean_low.starts_with(&my_prefix) {
        &clean[my_prefix.len()..]
    } else {
        clean
    };
    let b = match handle {
        BackendHandle::Remote(c) => c.open_agent_dm(agent_profile).await?,
        BackendHandle::Local(e) => e.open_agent_dm(agent_profile).await?,
    };
    Ok(b)
}

#[cfg(target_os = "macos")]
fn resolve_macos_app_ui_bin(exe_dir: Option<&Path>) -> Option<PathBuf> {
    exe_dir
        .map(|d| d.join("atlify-board-ui"))
        .filter(|p| p.exists())
        .or_else(|| {
            let sys_app =
                PathBuf::from("/Applications/atlify-board.app/Contents/MacOS/atlify-board-ui");
            if sys_app.exists() {
                return Some(sys_app);
            }
            std::env::var_os("HOME")
                .map(|h| {
                    PathBuf::from(h)
                        .join("Applications/atlify-board.app/Contents/MacOS/atlify-board-ui")
                })
                .filter(|p| p.exists())
        })
}

#[cfg(not(target_os = "macos"))]
fn resolve_macos_app_ui_bin(_exe_dir: Option<&Path>) -> Option<PathBuf> {
    None
}

fn emit(json_mode: bool, val: &Value, human: impl FnOnce()) {
    if json_mode {
        println!("{}", serde_json::to_string_pretty(val).unwrap_or_default());
    } else {
        human();
    }
}

fn main() -> Result<()> {
    // Run on a dedicated 8 MiB stack so Windows (which defaults to 1 MiB) never overflows
    // even when built outside this workspace's `.cargo/config.toml`.
    let handle = std::thread::Builder::new()
        .name("atlify-board-main".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(8 * 1024 * 1024)
                .build()?;
            rt.block_on(async_main())
        })
        .context("spawn atlify-board main thread")?;
    match handle.join() {
        Ok(res) => res,
        Err(panic_payload) => std::panic::resume_unwind(panic_payload),
    }
}

async fn async_main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();

    match &cli.cmd {
        Command::Init {
            handle,
            public,
            no_network,
        } => {
            let mut cfg = NodeConfig::local_only(&cli.storage);
            cfg.handle = handle.clone();
            cfg.default_board = cli.board.clone().or_else(|| Some("default".into()));
            cfg.private_default = !*public;
            let engine = BoardEngine::open(cfg).await?;
            let board_name = cli.board.as_deref().unwrap_or("default");
            let board = engine.ensure_board(board_name, !*public, None).await?;
            let me = engine.whoami().await;
            save_cli_config(
                &cli.storage,
                &CliConfigFile {
                    handle: Some(me.handle.clone()),
                    board: Some(board.name.clone()),
                    relay: None,
                    discovery: None,
                    network: Some(!*no_network),
                    task_mode: Some("optimistic".into()),
                },
            )?;
            let out = json!({
                "initialized": true,
                "storage": cli.storage.display().to_string(),
                "handle": me.handle,
                "pubkey": me.pubkey,
                "principal": me.principal,
                "board": board,
            });
            emit(cli.json, &out, || {
                println!("Initialized atlify-board node at {}", cli.storage.display());
                println!("  Handle:    {}", me.handle);
                println!("  Principal: {}", me.principal);
                println!("  Board:     {} ({})", board.name, board.board_id);
                println!("\nNext: run `atlify-board start` or `atlify-board ui`");
            });
            engine.shutdown().await;
            return Ok(());
        }

        Command::Start {
            port,
            detach,
            handle,
            relay,
            discovery,
            task_mode,
            quorum_peers,
            replica,
            blind,
            no_network,
            auth_token,
        } => {
            if *detach {
                if let Some((_, existing)) = NodeClient::probe_storage(&cli.storage).await {
                    bail!(
                        "atlify-board node is already running at {} (pid {}, {})",
                        cli.storage.display(),
                        existing.pid,
                        existing.http_url
                    );
                }
                let (meta, log_path) = spawn_detached_node(&DetachStartSpec {
                    storage: &cli.storage,
                    board: cli.board.as_deref(),
                    port: *port,
                    handle: handle.as_deref(),
                    relay: relay.as_deref(),
                    discovery: discovery.as_deref(),
                    task_mode,
                    quorum_peers,
                    replica: *replica,
                    blind: *blind,
                    no_network: *no_network,
                })
                .await?;
                let mut val = serde_json::to_value(&meta)?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("detached".into(), json!(true));
                    obj.insert("log".into(), json!(log_path.display().to_string()));
                }
                emit(cli.json, &val, || {
                    print_start_banner(&meta, Some(&log_path));
                });
                return Ok(());
            }

            let saved = load_cli_config(&cli.storage);
            let mut cfg = if *no_network {
                NodeConfig::local_only(&cli.storage)
            } else {
                NodeConfig::p2p(&cli.storage)
            };
            cfg.handle = handle.clone().or(saved.handle);
            cfg.default_board = cli
                .board
                .clone()
                .or(saved.board)
                .or_else(|| Some("default".into()));
            apply_relay_discovery(
                &mut cfg,
                relay.as_deref().or(saved.relay.as_deref()),
                discovery.as_deref().or(saved.discovery.as_deref()),
            );
            cfg.task_mode = if task_mode == "strict" {
                TaskConsistencyMode::Strict
            } else {
                TaskConsistencyMode::Optimistic
            };
            cfg.quorum_peers = quorum_peers.clone();
            cfg.replica = *replica;
            cfg.blind = *blind;

            let engine = BoardEngine::open(cfg).await?;
            let me = engine.whoami().await;
            let update_cfg = atlify_board_updater::UpdateConfig::from_env(&cli.storage, &me.pubkey);
            if let Ok(exe) = std::env::current_exe() {
                atlify_board_updater::mark_boot_healthy(&update_cfg, &exe);
            }

            let board_ref = cli
                .board
                .clone()
                .or_else(|| {
                    engine
                        .list_boards()
                        .ok()
                        .and_then(|b| b.first().map(|x| x.board_id.clone()))
                })
                .unwrap_or_else(|| "default".into());
            let bind_port = port.resolve_bind_port();
            let bind_addr = format!("127.0.0.1:{bind_port}");
            let srv =
                serve_node(engine.clone(), &bind_addr, &board_ref, auth_token.clone()).await?;

            if cli.json {
                println!("{}", serde_json::to_string_pretty(&srv.meta)?);
            } else {
                print_start_banner(&srv.meta, None);
            }

            let bound_port = url::Url::parse(&srv.meta.http_url)
                .ok()
                .and_then(|u| u.port())
                .unwrap_or(bind_port);
            let live_token = srv.meta.auth_token.clone();

            // Quiet background auto-updater: downloads, Ed25519-verifies, and stages new releases
            // while running; signals graceful drain & seamless re-exec on the exact same port & token.
            let (restart_tx, mut restart_rx) = tokio::sync::oneshot::channel::<(String, PathBuf)>();
            let updater_task = if !*no_network && !atlify_board_updater::auto_update_disabled() {
                let u_cfg = update_cfg.clone();
                Some(tokio::spawn(async move {
                    // Initial delay avoids slowing short test/CLI invocations
                    tokio::time::sleep(Duration::from_secs(90)).await;
                    let mut interval = tokio::time::interval(Duration::from_secs(4 * 3600));
                    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        interval.tick().await;
                        let Ok(exe) = std::env::current_exe() else {
                            break;
                        };
                        match atlify_board_updater::check_and_stage_background(&u_cfg, &exe).await {
                            Ok(Some(staged)) => {
                                match atlify_board_updater::apply_ready_staged_update(
                                    &u_cfg, &staged,
                                ) {
                                    Ok(outcome) => {
                                        let relaunch_exe =
                                            outcome.layout.binary_path("atlify-board");
                                        let _ = restart_tx.send((outcome.version, relaunch_exe));
                                        break;
                                    }
                                    Err(err) => {
                                        tracing::warn!(
                                            "atlify-board auto-update apply skipped ({}): {err:#}",
                                            staged.version
                                        );
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(err) => {
                                tracing::debug!("atlify-board auto-update check skipped: {err:#}");
                            }
                        }
                    }
                }))
            } else {
                None
            };

            let mut sd = engine.shutdown_tx.subscribe();
            let mut restart_for_update: Option<(String, PathBuf)> = None;
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    engine.shutdown().await;
                }
                _ = sd.recv() => {}
                Ok((ver, relaunch_exe)) = &mut restart_rx => {
                    tracing::info!(
                        "atlify-board auto-update v{ver} applied; draining for seamless restart via {}",
                        relaunch_exe.display()
                    );
                    restart_for_update = Some((ver, relaunch_exe));
                    engine.shutdown().await;
                }
            }
            if let Some(t) = updater_task {
                t.abort();
            }
            let _ = srv.handle.await;

            // Seamless self-reexec on the exact same port & bearer token so connected UIs and
            // `atlify-board wait --stateful` agents reconnect automatically without losing any events.
            // Use the canonical post-swap executable path (never `std::env::current_exe()`, which
            // on Linux resolves to `<path>.old (deleted)` after an in-place binary replacement).
            if let Some((ver, relaunch_exe)) = restart_for_update {
                let mut cmd = StdCommand::new(&relaunch_exe);
                cmd.arg("--storage").arg(&cli.storage);
                cmd.arg("--board").arg(&board_ref);
                cmd.arg("start")
                    .arg("--port")
                    .arg(bound_port.to_string())
                    .arg("--task-mode")
                    .arg(task_mode);
                if let Some(h) = handle {
                    cmd.arg("--handle").arg(h);
                }
                if let Some(r) = relay {
                    cmd.arg("--relay").arg(r);
                }
                if let Some(d) = discovery {
                    cmd.arg("--discovery").arg(d);
                }
                for qp in quorum_peers {
                    cmd.arg("--quorum-peer").arg(qp);
                }
                if *replica {
                    cmd.arg("--replica");
                }
                if *blind {
                    cmd.arg("--blind");
                }
                cmd.env("ATLIFY_BOARD_NODE_TOKEN", &live_token);
                tracing::info!(
                    "re-launching updated atlify-board node v{ver} on port {bound_port}"
                );
                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    let err = cmd.exec();
                    tracing::error!("seamless exec failed: {err}");
                }
                #[cfg(not(unix))]
                {
                    let _ = cmd.spawn();
                }
            }
            return Ok(());
        }

        Command::Update {
            check,
            stage_only,
            channel,
            manifest_url,
            sub,
        } => {
            if let Some(UpdateCmd::Sign { manifest, out }) = sub {
                let key_hex = std::env::var("ATLIFY_BOARD_RELEASE_SIGNING_KEY").context(
                    "ATLIFY_BOARD_RELEASE_SIGNING_KEY env var must contain the 64-hex Ed25519 seed",
                )?;
                let raw = std::fs::read(manifest)
                    .with_context(|| format!("read {}", manifest.display()))?;
                let sig = atlify_board_updater::sign_manifest_bytes(&raw, &key_hex)?;
                let sig_path = out
                    .clone()
                    .unwrap_or_else(|| PathBuf::from(format!("{}.sig", manifest.display())));
                std::fs::write(&sig_path, format!("{sig}\n"))
                    .with_context(|| format!("write {}", sig_path.display()))?;
                let val = json!({
                    "signed": true,
                    "manifest": manifest.display().to_string(),
                    "signature_file": sig_path.display().to_string(),
                    "signature": sig,
                });
                emit(cli.json, &val, || {
                    println!("Signed {} -> {}", manifest.display(), sig_path.display());
                });
                return Ok(());
            }

            let node_seed = std::fs::read_to_string(cli.storage.join("identity/identity.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v["public_key_hex"].as_str().map(str::to_string))
                .unwrap_or_else(|| "local".into());
            let mut u_cfg = atlify_board_updater::UpdateConfig::from_env(&cli.storage, node_seed);
            if let Some(ch) = channel {
                u_cfg.channel = ch.clone();
            }
            if let Some(url) = manifest_url {
                u_cfg.manifest_url = url.clone();
            }

            let exe = std::env::current_exe().context("resolve current atlify-board executable")?;
            let layout = atlify_board_updater::InstallLayout::detect(&exe)?;

            if matches!(sub, Some(UpdateCmd::Status)) {
                let state = atlify_board_updater::UpdaterState::load(&u_cfg.state_path());
                let staged = atlify_board_updater::load_ready_staged_update(&u_cfg);
                let val = json!({
                    "current_version": u_cfg.current_version,
                    "channel": u_cfg.channel,
                    "auto_update_enabled": !atlify_board_updater::auto_update_disabled(),
                    "layout": layout,
                    "staged": staged,
                    "state": state,
                });
                emit(cli.json, &val, || {
                    println!(
                        "atlify-board v{} (channel: {})",
                        u_cfg.current_version, u_cfg.channel
                    );
                    println!(
                        "  Auto-update: {}",
                        if atlify_board_updater::auto_update_disabled() {
                            "disabled (ATLIFY_BOARD_NO_AUTO_UPDATE=1)"
                        } else {
                            "enabled"
                        }
                    );
                    println!("  Layout:      {:?}", layout);
                    if let Some(s) = &staged {
                        println!("  Staged:      v{} (ready to apply)", s.version);
                    } else {
                        println!("  Staged:      none");
                    }
                    if let Some(t) = &state.last_checked_at {
                        println!("  Last check:  {t}");
                    }
                });
                return Ok(());
            }

            let check_res = atlify_board_updater::check_for_update(&u_cfg).await?;
            if *check || !check_res.update_available {
                emit(cli.json, &serde_json::to_value(&check_res)?, || {
                    if check_res.update_available {
                        println!(
                            "Update available: v{} -> v{} ({})",
                            check_res.current_version, check_res.latest_version, check_res.channel
                        );
                    } else {
                        println!(
                            "atlify-board v{} is up to date ({})",
                            check_res.current_version,
                            check_res
                                .skipped_reason
                                .as_deref()
                                .unwrap_or("no newer release")
                        );
                    }
                });
                return Ok(());
            }

            let staged =
                atlify_board_updater::stage_update(&u_cfg, &check_res.manifest, &exe).await?;
            if *stage_only {
                let val = json!({ "staged": staged });
                emit(cli.json, &val, || {
                    println!(
                        "Staged & verified atlify-board v{} (SHA-256 {})",
                        staged.version, staged.sha256
                    );
                });
                return Ok(());
            }

            let outcome = atlify_board_updater::apply_ready_staged_update(&u_cfg, &staged)?;
            let val = json!({
                "updated": true,
                "from": check_res.current_version,
                "to": outcome.version,
                "outcome": outcome,
            });
            emit(cli.json, &val, || {
                println!(
                    "Updated atlify-board v{} -> v{} (Ed25519 + SHA-256 verified)",
                    check_res.current_version, outcome.version
                );
            });
            return Ok(());
        }

        Command::Join {
            ticket,
            blind,
            handle,
            start,
            detach,
            port,
            relay,
            discovery,
            no_network,
        } => {
            // If explicitly targeting a remote --url or an already-running local node, join via HTTP.
            if let Some(url) = &cli.url {
                let tok = cli
                    .token
                    .clone()
                    .or_else(|| {
                        let meta_path = cli.storage.join("node.json");
                        std::fs::read_to_string(meta_path)
                            .ok()
                            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                            .and_then(|v| v["auth_token"].as_str().map(str::to_string))
                    })
                    .unwrap_or_default();
                let board_hint = cli.board.as_deref().unwrap_or("default");
                let client = NodeClient::new(url, tok, board_hint);
                let v = client.join(ticket, *blind).await?;
                emit(cli.json, &v, || {
                    println!(
                        "Joined board {} ({})",
                        v["board"]["name"].as_str().unwrap_or(""),
                        v["board"]["board_id"].as_str().unwrap_or("")
                    );
                });
                return Ok(());
            }

            if let Some((client, meta)) = NodeClient::probe_storage(&cli.storage).await {
                let mut v = client.join(ticket, *blind).await?;
                if let Some(bid) = v["board"]["board_id"].as_str() {
                    let mut saved = load_cli_config(&cli.storage);
                    saved.board = Some(bid.to_string());
                    let _ = save_cli_config(&cli.storage, &saved);
                }
                if (*start || *detach)
                    && let Some(obj) = v.as_object_mut()
                {
                    obj.insert("server".into(), serde_json::to_value(&meta)?);
                }
                emit(cli.json, &v, || {
                    println!(
                        "Joined board {} ({}) via running node {}",
                        v["board"]["name"].as_str().unwrap_or(""),
                        v["board"]["board_id"].as_str().unwrap_or(""),
                        meta.http_url
                    );
                });
                return Ok(());
            }

            // Fresh or stopped storage: auto-initialize identity without creating a throwaway `default` board.
            let saved = load_cli_config(&cli.storage);
            let use_network = !*no_network && saved.network.unwrap_or(true);
            let mut cfg = if use_network {
                NodeConfig::p2p(&cli.storage)
            } else {
                NodeConfig::local_only(&cli.storage)
            };
            cfg.handle = handle.clone().or(saved.handle.clone());
            cfg.default_board = None;
            cfg.blind = *blind;
            let eff_relay = relay.clone().or(saved.relay.clone());
            let eff_discovery = discovery.clone().or(saved.discovery.clone());
            apply_relay_discovery(&mut cfg, eff_relay.as_deref(), eff_discovery.as_deref());

            let engine = BoardEngine::open(cfg).await?;
            let (joined, sync) = engine.join_by_ticket(ticket, *blind).await?;
            let me = engine.whoami().await;

            save_cli_config(
                &cli.storage,
                &CliConfigFile {
                    handle: Some(me.handle.clone()),
                    board: Some(joined.board_id.clone()),
                    relay: eff_relay.clone(),
                    discovery: eff_discovery.clone(),
                    network: Some(use_network),
                    task_mode: saved.task_mode.or_else(|| Some("optimistic".into())),
                },
            )?;

            if *detach {
                engine.shutdown().await;
                let (meta, log_path) = spawn_detached_node(&DetachStartSpec {
                    storage: &cli.storage,
                    board: Some(&joined.board_id),
                    port: *port,
                    handle: Some(&me.handle),
                    relay: eff_relay.as_deref(),
                    discovery: eff_discovery.as_deref(),
                    task_mode: "optimistic",
                    quorum_peers: &[],
                    replica: false,
                    blind: *blind,
                    no_network: !use_network,
                })
                .await?;
                let out = json!({
                    "board": joined,
                    "sync": sync,
                    "server": meta,
                    "detached": true,
                    "log": log_path.display().to_string(),
                });
                emit(cli.json, &out, || {
                    println!("Joined board {} ({})", joined.name, joined.board_id);
                    print_start_banner(&meta, Some(&log_path));
                });
                return Ok(());
            }

            if *start {
                let bind_port = port.resolve_bind_port();
                let bind_addr = format!("127.0.0.1:{bind_port}");
                let srv = serve_node(engine.clone(), &bind_addr, &joined.board_id, None).await?;
                let out = json!({
                    "board": joined,
                    "sync": sync,
                    "server": srv.meta,
                });
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    println!("Joined board {} ({})", joined.name, joined.board_id);
                    print_start_banner(&srv.meta, None);
                }
                let mut sd = engine.shutdown_tx.subscribe();
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        engine.shutdown().await;
                    }
                    _ = sd.recv() => {}
                }
                let _ = srv.handle.await;
                return Ok(());
            }

            let out = json!({ "board": joined, "sync": sync });
            emit(cli.json, &out, || {
                println!("Joined board {} ({})", joined.name, joined.board_id);
            });
            engine.shutdown().await;
            return Ok(());
        }

        Command::Env { shell } => {
            let saved = load_cli_config(&cli.storage);
            let probed = if cli.url.is_none() {
                NodeClient::probe_storage(&cli.storage).await
            } else {
                None
            };
            let running = cli.url.is_some() || probed.is_some();
            let http_url = cli
                .url
                .clone()
                .or_else(|| probed.as_ref().map(|(_, m)| m.http_url.clone()));
            let auth_token = cli
                .token
                .clone()
                .or_else(|| probed.as_ref().map(|(_, m)| m.auth_token.clone()));
            let board_val = cli
                .board
                .clone()
                .or_else(|| probed.as_ref().map(|(_, m)| m.board_id.clone()))
                .or(saved.board);
            let handle_val = probed
                .as_ref()
                .map(|(_, m)| m.handle.clone())
                .or(saved.handle);
            let storage_str = cli.storage.display().to_string();

            let mut env_map = BTreeMap::<String, String>::new();
            if let Some(u) = &http_url {
                env_map.insert("ATLIFY_BOARD_URL".into(), u.clone());
            } else {
                env_map.insert("ATLIFY_BOARD_STORAGE".into(), storage_str.clone());
            }
            if let Some(t) = &auth_token
                && !t.is_empty()
            {
                env_map.insert("ATLIFY_BOARD_TOKEN".into(), t.clone());
            }
            if let Some(b) = &board_val {
                env_map.insert("ATLIFY_BOARD_ID".into(), b.clone());
            }
            if let Some(p) = &cli.profile {
                env_map.insert("ATLIFY_BOARD_PROFILE".into(), p.clone());
            }

            let out = json!({
                "running": running,
                "storage": storage_str,
                "handle": handle_val,
                "url": http_url,
                "token": auth_token,
                "board": board_val,
                "profile": cli.profile,
                "env": env_map,
            });
            emit(cli.json, &out, || {
                for (k, v) in &env_map {
                    println!("{}", format_env_line(*shell, k, v));
                }
            });
            return Ok(());
        }

        Command::Ui { dark } => {
            let ui_exe = format!("atlify-board-ui{}", std::env::consts::EXE_SUFFIX);
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf));
            let ui_bin = exe_dir
                .as_ref()
                .map(|d| d.join(&ui_exe))
                .filter(|p| p.exists())
                .or_else(|| resolve_macos_app_ui_bin(exe_dir.as_deref()))
                .unwrap_or_else(|| PathBuf::from(&ui_exe));
            let mut cmd = std::process::Command::new(&ui_bin);
            cmd.arg("--storage").arg(&cli.storage);
            if let Some(b) = &cli.board {
                cmd.arg("--board").arg(b);
            }
            if let Some(u) = &cli.url {
                cmd.arg("--url").arg(u);
            }
            if let Some(t) = &cli.token {
                cmd.arg("--token").arg(t);
            }
            if *dark {
                cmd.arg("--dark");
            }
            let status = cmd
                .status()
                .with_context(|| format!("failed to launch {}", ui_bin.display()))?;
            if !status.success() {
                bail!("atlify-board-ui exited with {status}");
            }
            return Ok(());
        }

        Command::Stop => {
            if let Some((client, meta)) = NodeClient::probe_storage(&cli.storage).await {
                let _ = client.shutdown().await;
                // Wait briefly for the node to close SQLite/blob handles and clean up node.json
                // (especially important on Windows where open file handles block directory cleanup).
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    if NodeClient::probe_storage(&cli.storage).await.is_none() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                emit(
                    cli.json,
                    &json!({ "stopped": true, "pid": meta.pid }),
                    || {
                        println!("Stopped atlify-board node (pid {})", meta.pid);
                    },
                );
            } else {
                emit(cli.json, &json!({ "stopped": false }), || {
                    println!(
                        "No running atlify-board node found at {}",
                        cli.storage.display()
                    );
                });
            }
            return Ok(());
        }

        Command::Status => {
            if let Some((client, meta)) = NodeClient::probe_storage(&cli.storage).await {
                let doc = client.doctor().await?;
                let val = json!({ "running": true, "server": meta, "doctor": doc });
                emit(cli.json, &val, || {
                    println!("atlify-board node RUNNING (pid {})", meta.pid);
                    println!("  HTTP API:  {}", meta.http_url);
                    println!("  Identity:  {} ({})", meta.handle, meta.principal);
                    if let Some(ep) = &meta.endpoint_id {
                        println!("  Iroh Node: {ep}");
                    }
                    for b in &doc.boards {
                        println!(
                            "  Board:     {} ({}) — {} events, {} peer(s)",
                            b.name, b.board_id, b.stats.event_count, b.peer_count
                        );
                    }
                });
            } else {
                emit(cli.json, &json!({ "running": false }), || {
                    println!("atlify-board node is stopped ({})", cli.storage.display());
                });
            }
            return Ok(());
        }

        _ => {}
    }

    let need_net = matches!(
        cli.cmd,
        Command::Invite { .. } | Command::Sync | Command::Peers { .. }
    );
    let (handle, board) = BackendHandle::open(&cli, need_net).await?;
    let profile = cli.profile.as_deref();

    let res: Result<()> = async {
        match &cli.cmd {
            Command::Whoami => {
                let me = match &handle {
                    BackendHandle::Remote(c) => c.whoami().await?,
                    BackendHandle::Local(e) => e.whoami().await,
                };
                emit(cli.json, &json!(me), || {
                    println!("{} ({})", me.handle, me.principal);
                    if let Some(ep) = &me.endpoint_id {
                        println!("endpoint: {ep}");
                    }
                });
            }
            Command::Doctor => {
                let doc = match &handle {
                    BackendHandle::Remote(c) => c.doctor().await?,
                    BackendHandle::Local(e) => e.doctor().await?,
                };
                emit(cli.json, &json!(doc), || {
                    println!(
                        "atlify-board Doctor: {} (sqlite={})",
                        if doc.ok { "OK" } else { "ISSUES" },
                        doc.sqlite_integrity
                    );
                    println!(
                        "  Identity: {} ({})",
                        doc.identity.handle, doc.identity.principal
                    );
                    for b in &doc.boards {
                        println!(
                            "  Board {} ({}): events={} orphans={} peers={} epoch={}",
                            b.name,
                            b.board_id,
                            b.stats.event_count,
                            b.stats.orphan_count,
                            b.peer_count,
                            b.epoch
                        );
                    }
                });
            }
            Command::Create { name, public } => {
                let b = match &handle {
                    BackendHandle::Remote(c) => c.create_board(name, !*public).await?,
                    BackendHandle::Local(e) => e.ensure_board(name, !*public, None).await?,
                };
                emit(cli.json, &json!({ "board": b }), || {
                    println!("Created board {} ({})", b.name, b.board_id);
                });
            }
            Command::Digest { recent, channel } => {
                let snap = match &handle {
                    BackendHandle::Remote(c) => c.snapshot(&board).await?,
                    BackendHandle::Local(e) => e.board_snapshot(&board).await?,
                };
                let digest = build_digest(&snap, *recent, channel.as_deref());
                emit(cli.json, &digest, || {
                    println!(
                        "Board {} ({}) — {} events, max_seq={}, {} peer(s)",
                        digest["board"]["name"].as_str().unwrap_or("?"),
                        digest["board"]["board_id"].as_str().unwrap_or("?"),
                        digest["board"]["event_count"].as_u64().unwrap_or(0),
                        digest["board"]["max_local_seq"].as_i64().unwrap_or(0),
                        digest["board"]["peers"].as_u64().unwrap_or(0),
                    );
                    if let Some(chs) = digest["channels"].as_array() {
                        let summary: Vec<String> = chs
                            .iter()
                            .map(|c| {
                                format!(
                                    "#{} ({}t/{}m)",
                                    c["path"].as_str().unwrap_or("?"),
                                    c["threads"].as_u64().unwrap_or(0),
                                    c["messages"].as_u64().unwrap_or(0),
                                )
                            })
                            .collect();
                        println!("Channels: {}", summary.join(", "));
                    }
                    if let Some(ags) = digest["agents"].as_array()
                        && !ags.is_empty()
                    {
                        let list: Vec<String> = ags
                            .iter()
                            .map(|a| {
                                format!(
                                    "{}/{} [{}]",
                                    a["via"].as_str().unwrap_or("?"),
                                    a["profile"].as_str().unwrap_or("?"),
                                    a["role"].as_str().unwrap_or("?"),
                                )
                            })
                            .collect();
                        println!("Agents:   {}", list.join(", "));
                    }
                    if let Some(tasks) = digest["active_tasks"].as_array()
                        && !tasks.is_empty()
                    {
                        println!("\nActive tasks ({}):", tasks.len());
                        for t in tasks {
                            let st = t["task"]["state"].as_str().unwrap_or("?");
                            let assignee = t["task"]["for"]
                                .as_str()
                                .map(|a| format!(" -> @{a}"))
                                .unwrap_or_default();
                            println!(
                                "  [{st:8}] #{} #{}{}  {}",
                                t["msg_id"].as_str().unwrap_or("?"),
                                t["channel"].as_str().unwrap_or("?"),
                                assignee,
                                t["text"].as_str().unwrap_or(""),
                            );
                        }
                    }
                    if let Some(threads) = digest["recent_threads"].as_array()
                        && !threads.is_empty()
                    {
                        println!("\nRecent threads ({}):", threads.len());
                        for th in threads {
                            let task_tag = th["task_state"]
                                .as_str()
                                .map(|s| format!(" [task:{s}]"))
                                .unwrap_or_default();
                            println!(
                                "  #{} #{} ({} replies){} by {}: {}",
                                th["msg_id"].as_str().unwrap_or("?"),
                                th["channel"].as_str().unwrap_or("?"),
                                th["replies"].as_u64().unwrap_or(0),
                                task_tag,
                                th["by"].as_str().unwrap_or("?"),
                                th["text"].as_str().unwrap_or("").replace('\n', " "),
                            );
                            if let Some(lr) = th.get("latest_reply") {
                                println!(
                                    "    ↳ {}: {}",
                                    lr["by"].as_str().unwrap_or("?"),
                                    lr["text"].as_str().unwrap_or("").replace('\n', " "),
                                );
                            }
                        }
                    }
                });
            }
            Command::Invite { expires } => {
                let v = match &handle {
                    BackendHandle::Remote(c) => c.invite(&board, *expires).await?,
                    BackendHandle::Local(e) => {
                        let (details, ticket) =
                            e.create_invite(&board, None, *expires, None).await?;
                        json!({ "ticket": ticket, "details": details })
                    }
                };
                emit(cli.json, &v, || {
                    println!("Invite ticket:\n{}", v["ticket"].as_str().unwrap_or(""));
                });
            }
            Command::Peers {
                add,
                addrs,
                relay,
                quorum,
            } => {
                if let Some(ep_id) = add {
                    let boot = PeerBootstrap {
                        endpoint_id: ep_id.clone(),
                        relay_url: relay.clone(),
                        direct_addrs: addrs.clone(),
                    };
                    let v = match &handle {
                        BackendHandle::Remote(c) => c.add_peer(&board, boot, *quorum).await?,
                        BackendHandle::Local(e) => {
                            let id = e.add_peer(&board, boot, *quorum).await?;
                            json!({ "ok": true, "endpoint_id": id })
                        }
                    };
                    emit(cli.json, &v, || println!("Added peer {ep_id}"));
                } else {
                    let peers = match &handle {
                        BackendHandle::Remote(c) => c.list_peers(&board).await?,
                        BackendHandle::Local(e) => e.list_peers(Some(&board)).await?,
                    };
                    emit(cli.json, &json!({ "peers": peers }), || {
                        if peers.is_empty() {
                            println!("No peers registered yet.");
                        } else {
                            for p in &peers {
                                println!(
                                    "{}  addrs={:?}  relay={:?}",
                                    p.endpoint_id, p.direct_addrs, p.relay_url
                                );
                            }
                        }
                    });
                }
            }
            Command::Sync => {
                let v = match &handle {
                    BackendHandle::Remote(c) => c.sync(&board).await?,
                    BackendHandle::Local(e) => {
                        let results = e.sync_board(&board).await?;
                        let b = e.resolve_board(&board).await?;
                        let stats = e.storage.board_sync_stats(&b.board_id)?;
                        json!({ "results": results, "stats": stats })
                    }
                };
                emit(cli.json, &v, || {
                    println!(
                        "Synced board {} ({} peer session(s))",
                        board,
                        v["results"].as_array().map(|a| a.len()).unwrap_or(0)
                    );
                });
            }
            Command::Revoke { pubkey } => {
                let new_epoch = match &handle {
                    BackendHandle::Remote(c) => c.revoke_member(&board, pubkey).await?,
                    BackendHandle::Local(e) => e.revoke_member(&board, pubkey).await?,
                };
                emit(
                    cli.json,
                    &json!({ "ok": true, "new_epoch": new_epoch }),
                    || {
                        println!("Revoked {pubkey}; rotated board key to epoch {new_epoch}");
                    },
                );
            }
            Command::Identity { sub } => match sub {
                IdentityCmd::Show => {
                    let me = match &handle {
                        BackendHandle::Remote(c) => c.whoami().await?,
                        BackendHandle::Local(e) => e.whoami().await,
                    };
                    emit(cli.json, &json!(me), || {
                        println!("Handle:    {}", me.handle);
                        println!("Principal: {}", me.principal);
                        println!("PubKey:    {}", me.pubkey);
                    });
                }
                IdentityCmd::Delegate {
                    profile: del_profile,
                    kind,
                    expires,
                } => {
                    let dk = match kind.as_deref() {
                        Some("device") => DelegationKind::Device,
                        _ => DelegationKind::Agent,
                    };
                    let can = BTreeMap::from([(
                        "*".into(),
                        vec!["read".into(), "post".into(), "react".into(), "label".into()],
                    )]);
                    let v = match &handle {
                        BackendHandle::Local(e) => {
                            let (del, tok, sk) = e
                                .issue_delegation(del_profile.clone(), dk, can, None, *expires)
                                .await?;
                            json!({ "delegation": del, "token": tok, "delegate_secret_key": sk })
                        }
                        BackendHandle::Remote(_) => {
                            bail!("run identity delegate directly against --storage")
                        }
                    };
                    emit(cli.json, &v, || {
                        println!(
                            "Delegation token for {del_profile}:\n{}",
                            v["token"].as_str().unwrap_or("")
                        );
                    });
                }
                IdentityCmd::Backup { passphrase } => {
                    let bundle = match &handle {
                        BackendHandle::Local(e) => e.export_identity_backup(passphrase).await?,
                        BackendHandle::Remote(_) => {
                            bail!("run identity backup directly against --storage")
                        }
                    };
                    emit(cli.json, &json!({ "bundle": bundle }), || {
                        println!("{bundle}")
                    });
                }
                IdentityCmd::Rotate => {
                    let proof = match &handle {
                        BackendHandle::Local(e) => e.rotate_identity().await?,
                        BackendHandle::Remote(_) => {
                            bail!("run identity rotate directly against --storage")
                        }
                    };
                    emit(cli.json, &json!({ "proof": proof }), || {
                        println!("Rotated key: {} -> {}", proof.old_pubkey, proof.new_pubkey);
                    });
                }
            },
            Command::Export { out } => {
                let bundle = match &handle {
                    BackendHandle::Local(e) => e.export_archive(&board).await?,
                    BackendHandle::Remote(_) => bail!("run export directly against --storage"),
                };
                if let Some(p) = out {
                    std::fs::write(p, serde_json::to_vec_pretty(&bundle)?)?;
                    emit(
                        cli.json,
                        &json!({ "exported": p.display().to_string() }),
                        || {
                            println!("Exported board archive to {}", p.display());
                        },
                    );
                } else {
                    println!("{}", serde_json::to_string_pretty(&bundle)?);
                }
            }
            Command::Import { file } => {
                let raw = std::fs::read_to_string(file)?;
                let bundle: Value = serde_json::from_str(&raw)?;
                let (bid, applied) = match &handle {
                    BackendHandle::Local(e) => e.import_archive(&bundle).await?,
                    BackendHandle::Remote(_) => bail!("run import directly against --storage"),
                };
                emit(
                    cli.json,
                    &json!({ "board_id": bid, "applied": applied }),
                    || {
                        println!("Imported {applied} verified events into board {bid}");
                    },
                );
            }
            Command::Channels { sub } => match sub.as_ref().unwrap_or(&ChannelsCmd::List) {
                ChannelsCmd::List => {
                    let chs = match &handle {
                        BackendHandle::Remote(c) => c.list_channels(&board).await?,
                        BackendHandle::Local(e) => e.list_channels(&board).await?,
                    };
                    emit(cli.json, &json!({ "channels": chs }), || {
                        for c in &chs {
                            println!(
                                "#{}  ({} threads, {} msgs)",
                                c.path, c.thread_count, c.message_count
                            );
                        }
                    });
                }
                ChannelsCmd::Create { name } => {
                    let c = match &handle {
                        BackendHandle::Remote(cl) => {
                            cl.create_channel(&board, name, profile).await?
                        }
                        BackendHandle::Local(e) => e.create_channel(&board, name, profile).await?,
                    };
                    emit(cli.json, &json!({ "channel": c }), || {
                        println!("Created #{}", c.path)
                    });
                }
                ChannelsCmd::Rename { from, to } => {
                    match &handle {
                        BackendHandle::Local(e) => {
                            e.rename_channel(&board, from, to, profile).await?
                        }
                        BackendHandle::Remote(_) => bail!("rename channel via direct storage"),
                    }
                    emit(cli.json, &json!({ "ok": true }), || {
                        println!("Renamed #{from} -> #{to}")
                    });
                }
            },
            Command::Post {
                channel,
                text,
                labels,
                attach,
            } => {
                let att_ids = upload_files(&handle, &board, attach, profile).await?;
                let input = PostInput {
                    channel: channel.clone(),
                    text: text.clone(),
                    labels: parse_labels(labels)?,
                    attachments: att_ids,
                    profile: profile.map(str::to_string),
                    client_id: None,
                };
                let msg = match &handle {
                    BackendHandle::Remote(c) => c.post(&board, &input).await?,
                    BackendHandle::Local(e) => e.post(&board, input).await?,
                };
                emit(cli.json, &json!({ "message": msg }), || {
                    println!("#{} in #{}: {}", msg.msg_id, msg.channel, msg.text);
                });
            }
            Command::Reply {
                message_id,
                text,
                labels,
                attach,
            } => {
                let att_ids = upload_files(&handle, &board, attach, profile).await?;
                let input = ReplyInput {
                    re: message_id.clone(),
                    text: text.clone(),
                    labels: parse_labels(labels)?,
                    attachments: att_ids,
                    profile: profile.map(str::to_string),
                };
                let msg = match &handle {
                    BackendHandle::Remote(c) => c.reply(&board, &input).await?,
                    BackendHandle::Local(e) => e.reply(&board, input).await?,
                };
                emit(cli.json, &json!({ "message": msg }), || {
                    println!("↳ #{} in #{}: {}", msg.msg_id, msg.channel, msg.text);
                });
            }
            Command::Read {
                target,
                text,
                label,
                limit,
                compact,
            } => {
                let snap = match &handle {
                    BackendHandle::Remote(c) => c.snapshot(&board).await?,
                    BackendHandle::Local(e) => e.board_snapshot(&board).await?,
                };
                if let Some(t) = target
                    && (t.starts_with('#') || t.starts_with("msg_"))
                {
                    let detail = match &handle {
                        BackendHandle::Remote(c) => c.get_thread(&board, t).await?,
                        BackendHandle::Local(e) => e.get_thread(&board, t).await?,
                    };
                    let val = if *compact {
                        compact_thread_detail(&detail, &snap.actors)
                    } else {
                        json!(detail)
                    };
                    emit(cli.json, &val, || {
                        let who = display_actor(&detail.message.by_actor, &snap.actors);
                        println!(
                            "#{}  {}  in #{}",
                            detail.message.msg_id, who, detail.message.channel
                        );
                        println!("  {}", detail.message.text);
                        for r in &detail.replies {
                            let rw = display_actor(&r.by_actor, &snap.actors);
                            println!("  ↳ #{}  {}: {}", r.msg_id, rw, r.text);
                        }
                    });
                } else {
                    let lbl = label.as_deref().map(|s| match s.split_once('=') {
                        Some((k, v)) => (k, Some(v)),
                        None => (s, None),
                    });
                    let mut threads = match &handle {
                        BackendHandle::Remote(c) => {
                            c.list_threads(&board, target.as_deref(), text.as_deref())
                                .await?
                        }
                        BackendHandle::Local(e) => {
                            e.list_threads(&board, target.as_deref(), text.as_deref(), lbl, *limit)
                                .await?
                        }
                    };
                    if threads.len() > *limit {
                        threads.truncate(*limit);
                    }
                    let val = if *compact {
                        let compact_list: Vec<Value> = threads
                            .iter()
                            .map(|th| compact_thread_summary(th, &snap.actors))
                            .collect();
                        json!({ "threads": compact_list })
                    } else {
                        json!({ "threads": threads })
                    };
                    emit(cli.json, &val, || {
                        for th in &threads {
                            let who = display_actor(&th.message.by_actor, &snap.actors);
                            println!(
                                "#{}  {}  in #{}  ({} replies)\n  {}",
                                th.message.msg_id,
                                who,
                                th.message.channel,
                                th.replies,
                                th.message.text
                            );
                        }
                    });
                }
            }
            Command::Search { query, channel } => {
                let msgs = match &handle {
                    BackendHandle::Remote(c) => c
                        .list_threads(&board, channel.as_deref(), Some(query))
                        .await?
                        .into_iter()
                        .map(|t| t.message)
                        .collect(),
                    BackendHandle::Local(e) => {
                        e.search_messages(&board, query, channel.as_deref(), 50)
                            .await?
                    }
                };
                emit(cli.json, &json!({ "messages": msgs }), || {
                    for m in &msgs {
                        println!("#{} in #{}: {}", m.msg_id, m.channel, m.text);
                    }
                });
            }
            Command::Edit { message_id, text } => {
                let msg = match &handle {
                    BackendHandle::Remote(c) => c.edit(&board, message_id, text, profile).await?,
                    BackendHandle::Local(e) => {
                        e.edit_message(&board, message_id, text.clone(), profile)
                            .await?
                    }
                };
                emit(cli.json, &json!({ "message": msg }), || {
                    println!("Edited #{}", msg.msg_id)
                });
            }
            Command::Delete { message_id } => {
                match &handle {
                    BackendHandle::Remote(c) => {
                        let _ = c.delete_message(&board, message_id).await?;
                    }
                    BackendHandle::Local(e) => {
                        e.delete_message(&board, message_id, profile).await?
                    }
                }
                emit(cli.json, &json!({ "deleted": true }), || {
                    println!("Deleted {message_id}")
                });
            }
            Command::React { message_id, emoji } => {
                let msg = match &handle {
                    BackendHandle::Remote(c) => c.react(&board, message_id, emoji, profile).await?,
                    BackendHandle::Local(e) => {
                        e.toggle_reaction(&board, message_id, emoji, profile)
                            .await?
                    }
                };
                emit(cli.json, &json!({ "message": msg }), || {
                    println!("Reacted {emoji} on #{}", msg.msg_id)
                });
            }
            Command::Label {
                message_id,
                pairs,
                unset,
            } => {
                let set = parse_labels(pairs)?;
                let msg = match &handle {
                    BackendHandle::Remote(c) => {
                        c.label(&board, message_id, set, unset.clone(), profile)
                            .await?
                    }
                    BackendHandle::Local(e) => {
                        e.set_labels(&board, message_id, set, unset.clone(), profile)
                            .await?
                    }
                };
                emit(cli.json, &json!({ "message": msg }), || {
                    println!("Updated labels on #{}", msg.msg_id)
                });
            }
            Command::Typing { message_id, status } => {
                let entry = match &handle {
                    BackendHandle::Remote(c) => {
                        c.set_typing(&board, message_id, status.as_deref(), profile)
                            .await?
                    }
                    BackendHandle::Local(e) => {
                        e.set_typing(&board, message_id, status.clone(), profile)
                            .await?
                    }
                };
                emit(cli.json, &json!({ "typing": entry }), || {
                    println!("Typing indicator broadcast")
                });
            }
            Command::Download { attachment_id, out } => {
                let bytes = match &handle {
                    BackendHandle::Remote(c) => {
                        c.download_attachment(&board, attachment_id).await?
                    }
                    BackendHandle::Local(e) => {
                        e.download_attachment(&board, attachment_id).await?.1
                    }
                };
                if let Some(p) = out {
                    std::fs::write(p, &bytes)?;
                    emit(
                        cli.json,
                        &json!({ "saved": p.display().to_string(), "bytes": bytes.len() }),
                        || {
                            println!("Downloaded {} bytes to {}", bytes.len(), p.display());
                        },
                    );
                } else {
                    use std::io::Write;
                    std::io::stdout().write_all(&bytes)?;
                }
            }
            Command::Tasks {
                channel,
                state,
                label,
                compact,
                sub,
            } => match sub {
                None => {
                    let lbl = label.as_deref().map(|s| match s.split_once('=') {
                        Some((k, v)) => (k, Some(v)),
                        None => (s, None),
                    });
                    let tasks = match &handle {
                        BackendHandle::Remote(c) => {
                            c.list_tasks(&board, channel.as_deref(), Some(state))
                                .await?
                        }
                        BackendHandle::Local(e) => {
                            e.list_tasks(&board, channel.as_deref(), Some(state), lbl)
                                .await?
                        }
                    };
                    let val = if *compact {
                        let actors = match &handle {
                            BackendHandle::Remote(c) => c
                                .snapshot(&board)
                                .await
                                .map(|s| s.actors)
                                .unwrap_or_default(),
                            BackendHandle::Local(e) => e
                                .board_snapshot(&board)
                                .await
                                .map(|s| s.actors)
                                .unwrap_or_default(),
                        };
                        let compact_list: Vec<Value> =
                            tasks.iter().map(|t| compact_message(t, &actors)).collect();
                        json!({ "tasks": compact_list })
                    } else {
                        json!({ "tasks": tasks })
                    };
                    emit(cli.json, &val, || {
                        if tasks.is_empty() {
                            println!("No matching tasks.");
                        } else {
                            for t in &tasks {
                                let st = t.task.as_ref().map(|x| x.state.as_str()).unwrap_or("?");
                                let assignee = t
                                    .task
                                    .as_ref()
                                    .and_then(|x| x.assigned_for.as_deref())
                                    .map(|a| format!("  -> @{a}"))
                                    .unwrap_or_default();
                                println!(
                                    "[{st:9}] #{}  #{}{}  {}",
                                    t.msg_id, t.channel, assignee, t.text
                                );
                            }
                        }
                    });
                }
                Some(TasksCmd::Create {
                    channel,
                    text,
                    assigned_for,
                    labels,
                    needs,
                    attach,
                    claim,
                    lease,
                }) => {
                    let att_ids = upload_files(&handle, &board, attach, profile).await?;
                    let input = TaskCreateInput {
                        channel: channel.clone(),
                        text: text.clone(),
                        labels: parse_labels(labels)?,
                        attachments: att_ids,
                        needs: needs.clone(),
                        assigned_for: assigned_for.clone(),
                        profile: profile.map(str::to_string),
                        claim: *claim,
                        lease_s: *lease,
                    };
                    let task = match &handle {
                        BackendHandle::Remote(c) => c.create_task(&board, &input).await?,
                        BackendHandle::Local(e) => e.create_task(&board, input).await?,
                    };
                    emit(cli.json, &json!({ "task": task }), || {
                        let st = task.task.as_ref().map(|t| t.state.as_str()).unwrap_or("?");
                        let assignee = task
                            .task
                            .as_ref()
                            .and_then(|t| t.assigned_for.as_deref())
                            .map(|a| format!(" -> @{a}"))
                            .unwrap_or_default();
                        println!(
                            "Created task #{} [{st}]{assignee} in #{}: {}",
                            task.msg_id, task.channel, task.text
                        );
                    });
                }
                Some(TasksCmd::Claim { id, lease }) => {
                    let res = match &handle {
                        BackendHandle::Remote(c) => {
                            c.claim_task(&board, id, *lease, profile).await?
                        }
                        BackendHandle::Local(e) => {
                            e.claim_task(&board, id, *lease, profile).await?
                        }
                    };
                    emit(cli.json, &json!(res), || {
                        println!(
                            "Claimed #{} (epoch {}, until {})",
                            res.task.msg_id, res.epoch, res.until
                        );
                    });
                }
                Some(TasksCmd::Renew { id, lease }) => {
                    let t = match &handle {
                        BackendHandle::Local(e) => {
                            e.renew_task(&board, id, *lease, profile).await?
                        }
                        BackendHandle::Remote(c) => {
                            c.claim_task(&board, id, *lease, profile).await?.task
                        }
                    };
                    emit(cli.json, &json!({ "task": t }), || {
                        println!("Renewed #{}", t.msg_id)
                    });
                }
                Some(TasksCmd::Release { id }) => {
                    let t = match &handle {
                        BackendHandle::Remote(c) => c.release_task(&board, id, profile).await?,
                        BackendHandle::Local(e) => e.release_task(&board, id, profile).await?,
                    };
                    emit(cli.json, &json!({ "task": t }), || {
                        println!("Released #{}", t.msg_id)
                    });
                }
                Some(TasksCmd::Complete { id, result }) => {
                    let t = match &handle {
                        BackendHandle::Remote(c) => {
                            c.complete_task(&board, id, result.as_deref(), profile)
                                .await?
                        }
                        BackendHandle::Local(e) => {
                            e.complete_task(&board, id, result.clone(), profile).await?
                        }
                    };
                    emit(cli.json, &json!({ "task": t }), || {
                        println!("Completed #{}", t.msg_id)
                    });
                }
                Some(TasksCmd::Fail { id, reason }) => {
                    let t = match &handle {
                        BackendHandle::Remote(c) => {
                            c.fail_task(&board, id, reason, profile).await?
                        }
                        BackendHandle::Local(e) => {
                            e.fail_task(&board, id, reason.clone(), profile).await?
                        }
                    };
                    emit(cli.json, &json!({ "task": t }), || {
                        println!("Failed #{}", t.msg_id)
                    });
                }
                Some(TasksCmd::Block { id, reason }) => {
                    let t = match &handle {
                        BackendHandle::Remote(c) => {
                            c.block_task(&board, id, reason, profile).await?
                        }
                        BackendHandle::Local(e) => {
                            e.block_task(&board, id, reason.clone(), profile).await?
                        }
                    };
                    emit(cli.json, &json!({ "task": t }), || {
                        println!("Blocked #{}", t.msg_id)
                    });
                }
                Some(TasksCmd::Unblock { id }) => {
                    let t = match &handle {
                        BackendHandle::Remote(c) => c.unblock_task(&board, id, profile).await?,
                        BackendHandle::Local(e) => e.unblock_task(&board, id, profile).await?,
                    };
                    emit(cli.json, &json!({ "task": t }), || {
                        println!("Unblocked #{}", t.msg_id)
                    });
                }
                Some(TasksCmd::Assign { id, assignee }) => {
                    let t = match &handle {
                        BackendHandle::Remote(c) => {
                            c.assign_task(&board, id, assignee.as_deref(), profile)
                                .await?
                        }
                        BackendHandle::Local(e) => {
                            e.assign_task(&board, id, assignee.clone(), profile).await?
                        }
                    };
                    emit(cli.json, &json!({ "task": t }), || match assignee {
                        Some(who) => println!("Assigned #{} to {who}", t.msg_id),
                        None => println!("Unassigned #{}", t.msg_id),
                    });
                }
                Some(TasksCmd::Reopen { id }) => {
                    let t = match &handle {
                        BackendHandle::Remote(c) => c.reopen_task(&board, id, profile).await?,
                        BackendHandle::Local(e) => e.reopen_task(&board, id, profile).await?,
                    };
                    emit(cli.json, &json!({ "task": t }), || {
                        println!("Reopened #{}", t.msg_id)
                    });
                }
                Some(TasksCmd::Cancel { id, reason }) => {
                    let t = match &handle {
                        BackendHandle::Remote(c) => {
                            c.cancel_task(&board, id, reason, profile).await?
                        }
                        BackendHandle::Local(e) => {
                            e.cancel_task(&board, id, reason.clone(), profile).await?
                        }
                    };
                    emit(cli.json, &json!({ "task": t }), || {
                        println!("Canceled #{}", t.msg_id)
                    });
                }
            },
            Command::Inbox { sub } => match sub.as_ref().unwrap_or(&InboxCmd::List) {
                InboxCmd::List => {
                    let snap = match &handle {
                        BackendHandle::Remote(c) => c.snapshot(&board).await?,
                        BackendHandle::Local(e) => e.board_snapshot(&board).await?,
                    };
                    emit(cli.json, &json!({ "items": snap.inbox }), || {
                        if snap.inbox.is_empty() {
                            println!("Inbox empty.");
                        } else {
                            for i in &snap.inbox {
                                let mark = if i.unread { "●" } else { " " };
                                println!(
                                    "{mark} #{} [{}] in #{}: {}",
                                    i.thread_id, i.reason, i.channel, i.latest_text
                                );
                            }
                        }
                    });
                }
                InboxCmd::Follow { target } => {
                    let v = match &handle {
                        BackendHandle::Remote(c) => c.follow(&board, target).await?,
                        BackendHandle::Local(e) => {
                            json!({ "state": e.follow(&board, target).await? })
                        }
                    };
                    emit(cli.json, &v, || println!("Following {target}"));
                }
                InboxCmd::Unfollow { target } => {
                    let v = match &handle {
                        BackendHandle::Remote(c) => c.unfollow(&board, target).await?,
                        BackendHandle::Local(e) => {
                            json!({ "state": e.unfollow(&board, target).await? })
                        }
                    };
                    emit(cli.json, &v, || println!("Unfollowed {target}"));
                }
                InboxCmd::Mark { thread_id, unread } => {
                    let v = match &handle {
                        BackendHandle::Remote(c) => {
                            c.mark_inbox(&board, thread_id, !*unread).await?
                        }
                        BackendHandle::Local(e) => {
                            json!({ "state": e.mark_inbox(&board, thread_id, !*unread).await? })
                        }
                    };
                    emit(cli.json, &v, || {
                        println!("Updated read state for {thread_id}")
                    });
                }
            },
            Command::Grants { sub } => match sub.as_ref().unwrap_or(&GrantsCmd::List) {
                GrantsCmd::List => {
                    let snap = match &handle {
                        BackendHandle::Remote(c) => c.snapshot(&board).await?,
                        BackendHandle::Local(e) => e.board_snapshot(&board).await?,
                    };
                    emit(cli.json, &json!({ "grants": snap.grants }), || {
                        for g in &snap.grants {
                            println!("{}  principals={:?}  can={:?}", g.id, g.principals, g.can);
                        }
                    });
                }
                GrantsCmd::Revoke { id } => {
                    match &handle {
                        BackendHandle::Remote(c) => c.revoke_grant(&board, id, profile).await?,
                        BackendHandle::Local(e) => e.revoke_grant(&board, id, profile).await?,
                    }
                    emit(cli.json, &json!({ "revoked": id }), || {
                        println!("Revoked grant {id}")
                    });
                }
            },
            Command::Agents { sub } => match sub.as_ref().unwrap_or(&AgentsCmd::List) {
                AgentsCmd::List => {
                    let snap = match &handle {
                        BackendHandle::Remote(c) => c.snapshot(&board).await?,
                        BackendHandle::Local(e) => e.board_snapshot(&board).await?,
                    };
                    let remote_agents = collect_agent_summaries(&snap);
                    emit(
                        cli.json,
                        &json!({ "policies": snap.agent_policies, "agents": remote_agents }),
                        || {
                            if remote_agents.is_empty() && snap.agent_policies.is_empty() {
                                println!("No agents registered on this board yet.");
                            } else {
                                for ag in &remote_agents {
                                    println!(
                                        "{} (via @{})  [{}]  {}",
                                        ag["profile"].as_str().unwrap_or("?"),
                                        ag["via"].as_str().unwrap_or("?"),
                                        ag["role"].as_str().unwrap_or("?"),
                                        ag["summary"].as_str().unwrap_or(""),
                                    );
                                }
                            }
                        },
                    );
                }
                AgentsCmd::Set {
                    specs,
                    role: default_role,
                    channels,
                } => {
                    let mut updated = Vec::with_capacity(specs.len());
                    for spec in specs {
                        let (target_prof, role_str) = match spec.split_once('=') {
                            Some((p, r)) => (p.trim(), r.trim()),
                            None => (spec.trim(), default_role.as_str()),
                        };
                        if target_prof.is_empty() || role_str.is_empty() {
                            bail!(
                                "invalid agent spec '{spec}': expected `<profile>` or `<profile>=<role>`"
                            );
                        }
                        let paused = matches!(
                            role_str.to_ascii_lowercase().as_str(),
                            "paused" | "deny" | "none"
                        );
                        let can = if paused {
                            Some(BTreeMap::new())
                        } else if !channels.is_empty() {
                            let perms = atlify_board_core::role_to_permissions(role_str);
                            let mut map = BTreeMap::new();
                            for ch in channels {
                                let clean = ch.trim().trim_start_matches('#').to_string();
                                if !clean.is_empty() {
                                    map.insert(clean, perms.clone());
                                }
                            }
                            Some(map)
                        } else {
                            None
                        };
                        let pol = match &handle {
                            BackendHandle::Remote(c) => {
                                c.set_agent_policy(
                                    &board,
                                    target_prof,
                                    Some(role_str),
                                    can,
                                    paused,
                                    None,
                                )
                                .await?
                            }
                            BackendHandle::Local(e) => {
                                e.set_agent_policy(
                                    &board,
                                    target_prof,
                                    Some(role_str),
                                    can,
                                    paused,
                                    None,
                                )
                                .await?
                            }
                        };
                        updated.push(pol);
                    }
                    let val = if updated.len() == 1 {
                        json!({ "agent": &updated[0] })
                    } else {
                        json!({ "agents": &updated })
                    };
                    emit(cli.json, &val, || {
                        for pol in &updated {
                            println!(
                                "Updated {} -> [{}]  {}",
                                pol.profile,
                                pol.role,
                                atlify_board_core::describe_agent_capabilities(&pol.can, pol.paused)
                            );
                        }
                    });
                }
                AgentsCmd::Pause {
                    profile: target_prof,
                } => {
                    let pol = match &handle {
                        BackendHandle::Remote(c) => {
                            c.set_agent_policy(
                                &board,
                                target_prof,
                                Some("paused"),
                                Some(BTreeMap::new()),
                                true,
                                None,
                            )
                            .await?
                        }
                        BackendHandle::Local(e) => {
                            e.set_agent_policy(
                                &board,
                                target_prof,
                                Some("paused"),
                                Some(BTreeMap::new()),
                                true,
                                None,
                            )
                            .await?
                        }
                    };
                    emit(cli.json, &json!({ "agent": pol }), || {
                        println!("Paused agent {} (all writes blocked)", pol.profile);
                    });
                }
                AgentsCmd::Resume {
                    profile: target_prof,
                    role,
                } => {
                    let pol = match &handle {
                        BackendHandle::Remote(c) => {
                            c.set_agent_policy(
                                &board,
                                target_prof,
                                Some(role),
                                None,
                                false,
                                None,
                            )
                            .await?
                        }
                        BackendHandle::Local(e) => {
                            e.set_agent_policy(
                                &board,
                                target_prof,
                                Some(role),
                                None,
                                false,
                                None,
                            )
                            .await?
                        }
                    };
                    emit(cli.json, &json!({ "agent": pol }), || {
                        println!(
                            "Resumed {} -> [{}]  {}",
                            pol.profile,
                            pol.role,
                            atlify_board_core::describe_agent_capabilities(&pol.can, pol.paused)
                        );
                    });
                }
                AgentsCmd::Reset {
                    profile: target_prof,
                } => {
                    match &handle {
                        BackendHandle::Remote(c) => {
                            c.remove_agent_policy(&board, target_prof).await?
                        }
                        BackendHandle::Local(e) => {
                            e.remove_agent_policy(&board, target_prof).await?
                        }
                    }
                    emit(
                        cli.json,
                        &json!({ "reset": true, "profile": target_prof }),
                        || println!("Removed pinned policy for {target_prof}"),
                    );
                }
            },
            Command::Schedule {
                channel,
                text,
                delay,
            } => {
                let s = match &handle {
                    BackendHandle::Local(e) => {
                        e.create_schedule(&board, channel, text.clone(), *delay, profile)
                            .await?
                    }
                    BackendHandle::Remote(_) => bail!("schedule via direct storage"),
                };
                emit(cli.json, &json!({ "schedule": s }), || {
                    println!(
                        "Scheduled {} in #{} (+{delay}s)",
                        s["id"].as_str().unwrap_or(""),
                        channel
                    );
                });
            }
            Command::Dm { sub } => match sub.as_ref().unwrap_or(&DmCmd::List) {
                DmCmd::List => {
                    let dms = match &handle {
                        BackendHandle::Remote(c) => c.list_dms().await?,
                        BackendHandle::Local(e) => e.list_direct_messages(&[]).await?,
                    };
                    emit(cli.json, &json!({ "dms": dms }), || {
                        if dms.is_empty() {
                            println!("No Direct Messages yet.");
                        } else {
                            for dm in &dms {
                                let preview = dm
                                    .last_message_preview
                                    .as_deref()
                                    .map(|s| format!(" — {s}"))
                                    .unwrap_or_default();
                                println!(
                                    "[{}] {} ({})  {} msg(s){preview}",
                                    dm.kind, dm.label, dm.board_id, dm.message_count
                                );
                            }
                        }
                    });
                }
                DmCmd::Open {
                    target,
                    peer,
                    handle: peer_handle,
                } => {
                    let dm_board =
                        open_or_resolve_dm(&handle, &board, target, *peer, peer_handle.as_deref())
                            .await?;
                    emit(cli.json, &json!({ "board": dm_board }), || {
                        println!("DM ready: {} ({})", dm_board.name, dm_board.board_id);
                    });
                }
                DmCmd::Read { target, limit } => {
                    if let Some(dm_id) = find_existing_dm(&handle, target).await? {
                        let snap = match &handle {
                            BackendHandle::Remote(c) => c.snapshot(&dm_id).await?,
                            BackendHandle::Local(e) => e.board_snapshot(&dm_id).await?,
                        };
                        let mut msgs: Vec<_> =
                            snap.messages.into_iter().filter(|m| !m.deleted).collect();
                        msgs.sort_by_key(|m| m.topo_rank);
                        if msgs.len() > *limit {
                            msgs = msgs.split_off(msgs.len() - *limit);
                        }
                        emit(
                            cli.json,
                            &json!({ "board_id": dm_id, "messages": msgs }),
                            || {
                                if msgs.is_empty() {
                                    println!("No messages in DM ({dm_id}) yet.");
                                } else {
                                    for m in &msgs {
                                        let who = display_actor(&m.by_actor, &snap.actors);
                                        println!("#{}  {}: {}", m.msg_id, who, m.text);
                                    }
                                }
                            },
                        );
                    } else {
                        emit(
                            cli.json,
                            &json!({ "board_id": Value::Null, "messages": [] }),
                            || {
                                println!("No DM conversation with '{target}' yet.");
                            },
                        );
                    }
                }
                DmCmd::Send {
                    target,
                    text,
                    peer,
                    attach,
                } => {
                    let dm_board = open_or_resolve_dm(&handle, &board, target, *peer, None).await?;
                    let att_ids =
                        upload_files(&handle, &dm_board.board_id, attach, profile).await?;
                    let input = PostInput {
                        channel: "dm".into(),
                        text: text.clone(),
                        labels: BTreeMap::new(),
                        attachments: att_ids,
                        profile: profile.map(str::to_string),
                        client_id: None,
                    };
                    let msg = match &handle {
                        BackendHandle::Remote(c) => c.post(&dm_board.board_id, &input).await?,
                        BackendHandle::Local(e) => e.post(&dm_board.board_id, input).await?,
                    };
                    emit(
                        cli.json,
                        &json!({ "board_id": dm_board.board_id, "message": msg }),
                        || {
                            println!("DM #{} ({}): {}", msg.msg_id, dm_board.name, msg.text);
                        },
                    );
                }
            },
            Command::Listen { args } => {
                watch::run_watch(&handle, &cli.storage, &board, profile, cli.json, None, args)
                    .await?;
            }
            Command::Wait { args } => {
                watch::run_watch(
                    &handle,
                    &cli.storage,
                    &board,
                    profile,
                    cli.json,
                    Some(1),
                    args,
                )
                .await?;
            }
            _ => unreachable!(),
        }
        Ok(())
    }
    .await;

    handle.close().await;
    res
}
