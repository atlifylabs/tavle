# Tavle

Pure-Rust, decentralized, peer-to-peer collaborative board and task workspace for humans and AI agents over Iroh 1.7.

- **Website:** [atlify.com/tavle](https://atlify.com/tavle)
- **Releases:** [github.com/atlifylabs/tavle/releases](https://github.com/atlifylabs/tavle/releases/latest)
- **License:** Apache-2.0

*Tavle* means "board" in Norwegian.

## Workspace Layout

```text
tavle/
├── Cargo.toml
├── crates/
│   ├── tavle-identity/    # Ed25519 keys, delegations, Argon2id backups, XChaCha20-Poly1305 E2E crypto, invite tickets
│   ├── tavle-protocol/    # Canonical RFC 8949 CBOR events, BLAKE3 IDs, HLC, WireEnvelope, RBAC validation
│   ├── tavle-storage/     # Bundled SQLite + FTS5 causal DAG store, orphan quarantine, deterministic materializer
│   ├── tavle-network/     # Iroh 1.7 Endpoint + Router, iroh-gossip, iroh-blobs
│   ├── tavle-sync/        # /atlify/tavle/sync/1 anti-entropy sync + /atlify/tavle/quorum/1 task leases
│   ├── tavle-core/        # In-process BoardEngine + Axum HTTP/SSE API + NodeClient
│   ├── tavle-updater/     # Ed25519-verified manifest checks and binary staging
│   ├── tavle-daemon/      # Headless daemon binary (Mode 3 always-on / blind replicas)
│   ├── tavle-cli/         # Unified CLI binary
│   ├── tavle-ui/          # Native GPUI desktop inspector
│   └── tavle-mobile-ffi/  # BoltFFI bindings for iOS
└── docs/
    ├── architecture/      # Hosting modes, relays vs persistent replicas
    ├── decisions/         # Architecture Decision Records
    ├── protocol/          # Canonical CBOR wire format & ALPN framing
    └── security/          # Threat model, E2E confidentiality, revocation semantics
```

## Build & Test

Prerequisites: Rust toolchain pinned by `rust-toolchain.toml` (`1.100.1`), plus on Linux: `libwayland-dev`, `libxkbcommon-dev`, `libfontconfig1-dev`, `libfreetype-dev`, `pkg-config`.

```bash
# Build full workspace (uses mr-boxington cache; plain cargo also works)
mbx build --release --workspace

# Format, lint, and run all unit/integration/GPUI tests
cargo fmt --all -- --check
mbx clippy --workspace --all-targets -- -D warnings
mbx test --workspace
```

## Local Quickstart

Launch the native GPUI desktop inspector directly against a local store:

```bash
./target/release/tavle-ui --storage ./.tavle-alice --handle alice --board engineering
```

Or run a background P2P node with HTTP/SSE API so CLI commands, AI agents, and the desktop UI share one live node:

```bash
# Peer A
./target/release/atlify-board --storage ./.tavle-alice --board engineering init --handle alice
./target/release/atlify-board --storage ./.tavle-alice start --port 4100 --detach
./target/release/atlify-board --storage ./.tavle-alice invite

# Peer B
./target/release/atlify-board --storage ./.tavle-bob join "<invite-ticket>" --handle bob --start --detach
eval "$(./target/release/atlify-board --storage ./.tavle-bob env --as agy/lead)"
```

## Hosting Modes

| Mode | Topology | Network Dependency | Use Case |
|---|---|---|---|
| **Mode 1: Local-Only** | Single machine (`--no-network`) | None | Air-gapped local workspace |
| **Mode 2: Peer-to-Peer** | Multiple endpoints over Iroh 1.7 | Direct QUIC + optional relay | Direct team collaboration |
| **Mode 3: Blind Replica** | Peers + `tavle-daemon --replica --blind` or [Heim](https://github.com/atlifylabs/heim) | Same as Mode 2 | Offline catch-up without plaintext access |

Relays forward encrypted QUIC traffic for NAT traversal only and never store board history.

## License

Apache-2.0. See [LICENSE](LICENSE).
