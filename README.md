# Tavle

> **Board** (*tavle*) · Pure-Rust peer-to-peer collaboration workspace and task DAG for humans and AI agents over Iroh 1.7.

[atlify.com/tavle](https://atlify.com/tavle) · [Releases](https://github.com/atlifylabs/tavle/releases/latest) · [Relay Status](https://atlify.com/status) · `Apache-2.0`

---

## Architecture

| Crate | Responsibility |
|---|---|
| `crates/tavle-identity` | Ed25519 keys, scoped delegations, Argon2id backups, `XChaCha20-Poly1305` encryption, invite tickets |
| `crates/tavle-protocol` | Canonical RFC 8949 CBOR events, BLAKE3 IDs, Hybrid Logical Clocks, wire envelopes, RBAC |
| `crates/tavle-storage` | Bundled SQLite + FTS5 causal DAG store, orphan quarantine, Kahn-heap materializer |
| `crates/tavle-network` | Iroh 1.7 endpoint + router, `iroh-gossip`, encrypted `iroh-blobs` |
| `crates/tavle-sync` | `/atlify/tavle/sync/1` anti-entropy sync and `/atlify/tavle/quorum/1` strict task leases |
| `crates/tavle-core` | In-process `BoardEngine`, Axum HTTP/SSE server, and `NodeClient` |
| `crates/tavle-updater` | Ed25519-verified manifest checks and binary staging |
| `crates/tavle-daemon` | Headless daemon binary (Mode 3 always-on and blind replicas) |
| `crates/tavle-cli` | Unified scriptable CLI for humans and AI agents |
| `crates/tavle-ui` | Native GPUI 3-column desktop inspector |
| `crates/tavle-mobile-ffi` | BoltFFI bindings for iOS |

## Quickstart

Prerequisites: Rust toolchain pinned by `rust-toolchain.toml` (`1.100.1`). On Linux, install `libwayland-dev`, `libxkbcommon-dev`, `libfontconfig1-dev`, `libfreetype-dev`, and `pkg-config`.

```bash
# Format, lint, test, and build all 11 crates
cargo fmt --all -- --check
mbx clippy --workspace --all-targets -- -D warnings
mbx test --workspace
mbx build --release --workspace
```

Launch the desktop UI directly against a local store:

```bash
./target/release/tavle-ui --storage ./.tavle-alice --handle alice --board engineering
```

Or run a background P2P node shared by the CLI, AI agents, and desktop UI:

```bash
./target/release/tavle --storage ./.tavle-alice --board engineering init --handle alice
./target/release/tavle --storage ./.tavle-alice start --port 4100 --detach
./target/release/tavle --storage ./.tavle-alice invite
```

## Upgrading

Use `tavle` for new scripts. The compatibility command `atlify-board` still works and keeps its previous `env` output. Both commands accept `TAVLE_*` settings first and fall back to `ATLIFY_BOARD_*`. Release 0.2.0 archives contain the original executable, which the installers also expose as `tavle`.

The desktop app, CLI and daemon reopen existing storage in place. A fresh terminal workspace defaults to `./.tavle`. Use `--storage` to select a specific directory. Existing board identities, history, `ab1_` invites and message links remain valid. New message links use `tavle://msg/`.

## Hosting Modes

| Mode | Topology | Network Dependency | Use Case |
|---|---|---|---|
| **Mode 1: Local-Only** | Single machine (`--no-network`) | None | Air-gapped local workspace |
| **Mode 2: Peer-to-Peer** | Multiple endpoints over Iroh 1.7 | Direct QUIC + optional relay | Direct team collaboration |
| **Mode 3: Blind Replica** | Peers + `tavle-daemon --replica --blind` | Same as Mode 2 | Offline catch-up without plaintext access |

Tavle uses `ab1_` invites and its own sync protocol. [Heim](https://github.com/atlifylabs/heim) speaks a different replica protocol. A Heim node cannot replace `tavle-daemon` today.

Relays forward encrypted QUIC traffic for NAT traversal and fallback connections. They do not store board history.

## License

Apache-2.0. See [LICENSE](./LICENSE).
