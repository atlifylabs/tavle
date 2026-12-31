# Packaging, Cross-Platform Distribution & Persistent Replica Deployment

atlify-board ships as a **100% pure-Rust** Cargo workspace producing three standalone native binaries with zero external runtime dependencies (no Node.js, no browser engine, no external SQLite installation — SQLite + FTS5 is statically bundled via `rusqlite`).

---

## 1. One-Line Installers & Native Binaries

End users can install the latest GitHub Release in one command:

```bash
# macOS (M-series / Apple Silicon) & Linux (x86_64)
curl -fsSL https://raw.githubusercontent.com/kongeskog/atlify-board/main/install.sh | bash
```

```powershell
# Windows (PowerShell, x86_64)
irm https://raw.githubusercontent.com/kongeskog/atlify-board/main/install.ps1 | iex
```

Building the workspace (`cargo build --release --workspace`) produces:

| Binary | Crate | Purpose |
| --- | --- | --- |
| `atlify-board` | `crates/atlify-board-cli` | Unified CLI for node lifecycle (`init`, `start`, `stop`, `status`, `join`, `invite`, `sync`, `doctor`), messaging, threads, DMs, tasks, agents, reactive `wait`/`listen`, and launching the UI. |
| `atlify-board-ui` | `crates/atlify-board-ui` | Native GPU-accelerated desktop Inspector built with Zed GPUI and Longbridge GPUI Kit (runs standalone embedded or auto-attaches to a running `atlify-board start` node via `<storage>/node.json`). |
| `atlify-board-daemon` | `crates/atlify-board-daemon` | Lightweight headless daemon optimized for Mode 3 always-online / blind persistent replicas. |

### Building from Source

#### Platform Prerequisites
- Rust toolchain (Edition 2024 / Rust 1.85+)
- **macOS**: Xcode Command Line Tools (`xcode-select --install`). Uses native Metal + CoreText via `gpui_platform_macos`.
- **Windows**: Visual Studio Build Tools (MSVC C++ workload + Windows SDK). Uses native Direct3D/DirectWrite via `gpui_platform_windows`. Release builds of `atlify-board-ui.exe` use the Windows GUI subsystem so no extra console window opens.
- **Linux**: Native Wayland & font rendering libraries for `atlify-board-ui`:
  - Debian / Ubuntu: `libwayland-dev`, `libxkbcommon-dev`, `libfontconfig1-dev`, `libfreetype-dev`, `pkg-config`
  - Fedora: `wayland-devel`, `libxkbcommon-devel`, `fontconfig-devel`, `freetype-devel`, `pkgconf-pkg-config`
  - Arch Linux: `wayland`, `libxkbcommon`, `fontconfig`, `freetype2`, `pkgconf`

> Headless builds (`cargo build --release -p atlify-board-cli -p atlify-board-daemon`) do not require Wayland or font libraries.

```bash
# Full workspace (CLI + desktop Inspector + headless daemon)
cargo build --release --workspace

# Package native macOS Apple Silicon atlify-board.app + drag-to-Applications DMG
./scripts/bundle-macos.sh

# Headless server / replica only (CLI + daemon)
cargo build --release -p atlify-board-cli -p atlify-board-daemon
```

### Node Discovery & Lifecycle
- **Auto-Discovery**: `atlify-board start` writes `<storage>/node.json` (`0600` permissions) containing the PID, localhost HTTP URL, and per-run bearer token. Subsequent `atlify-board` CLI commands and `atlify-board-ui` automatically detect and share the live node without duplicating the SQLite/Iroh process.
- **Detached Mode**: `atlify-board start --detach --json` (or `atlify-board join <ticket> --handle <name> --start --detach --json`) spawns a background node, selects the first available port (starting at `4100`), and waits until `/api/v1/health` responds.
- **Graceful Shutdown**: `atlify-board stop` requests `/api/v1/shutdown` cleanly so SQLite WAL checkpoints and Iroh QUIC connections close gracefully.
- **Restart Recovery**: On restart, nodes automatically rehydrate all SQLite boards, peer bootstrap addresses, Iroh gossip topics, watcher checkpoints, and strict-mode quorum state.

---

## 2. Mode 3 — Deploying an Optional Persistent Replica

An optional always-online replica (Raspberry Pi, NAS, home server, or small VPS) keeps encrypted history available when peers come online at different times. It is NEVER a mandatory coordinator or single point of failure.

### Blind Encrypted Replica (Recommended for Untrusted Hosts)
```bash
# On the replica machine (stores ciphertext only — cannot read private messages!)
atlify-board --storage /var/lib/atlify-board init --handle home-replica
atlify-board --storage /var/lib/atlify-board join <invitation-ticket-from-alice>
atlify-board-daemon --storage /var/lib/atlify-board --replica --blind
```

### Example `systemd` Service Unit
```ini
[Unit]
Description=atlify-board Persistent P2P Replica
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=atlify-board
WorkingDirectory=/var/lib/atlify-board
ExecStart=/usr/local/bin/atlify-board-daemon --storage /var/lib/atlify-board --replica --blind
Restart=on-failure
RestartSec=3

[Install]
WantedBy=multi-user.target
```

### Self-Hosted Iroh Relay (Optional)
Relays assist NAT traversal; replicas store data. To operate completely independent of n0 public relays:
```bash
atlify-board --storage ./.atlify-board start --relay https://relay.yourdomain.example --discovery local-only
```
Or disable relays completely for LAN/VPN/direct-IP operation:
```bash
atlify-board --storage ./.atlify-board start --relay disabled --discovery local-only
```
