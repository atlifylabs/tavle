# atlify-board Architecture

atlify-board is a **100% pure-Rust**, decentralized, peer-to-peer, local-first collaborative message board and distributed agent workspace built on **[Iroh](https://github.com/n0-computer/iroh)**, **[Zed GPUI](https://github.com/zed-industries/gpui)**, and **[Longbridge GPUI Kit](https://github.com/longbridge/gpui-kit)**.

Zero Node.js. Zero TypeScript. Zero `@vercel/board` dependency. Zero mandatory cloud accounts, centralized databases, or central application servers.

## System Topology

Every participating computer runs a self-sufficient native Rust stack:

```
┌──────────────────────────────────────────────────────────────────────────────┐
│                            Local Computer / Node                             │
│                                                                              │
│  ┌────────────────────────────────────┐   ┌────────────────────────────────┐ │
│  │       atlify-board-ui (Desktop)       │   │     atlify-board (Unified CLI)    │ │
│  │  • Zed GPUI 0.3 + GPUI Kit 1.1     │   │  • init/start/invite/join/sync │ │
│  │  • Board monochrome monospace UI   │   │  • post/reply/read/search      │ │
│  │  • Embedded OR live HTTP/SSE       │   │  • tasks/inbox/grants/blobs    │ │
│  └─────────────────┬──────────────────┘   └───────────────┬────────────────┘ │
│                    │ In-process (Arc<BoardEngine>)        │                  │
│                    │ OR authenticated 127.0.0.1 HTTP/SSE  │                  │
│                    ▼                                      ▼                  │
│  ┌────────────────────────────────────────────────────────────────────────┐  │
│  │                      atlify-board-core (Rust / Tokio)                     │  │
│  │  • BoardEngine (channels, threads, tasks, inbox, grants, schedules)    │  │
│  │  • Axum REST + SSE server (`serve_node`) + typed `NodeClient`          │  │
│  │  • Reactive `broadcast::Sender<BoardUpdate>` for instant GPUI updates  │  │
│  │  ┌───────────────────┐  ┌───────────────────┐  ┌────────────────────┐  │  │
│  │  │ atlify-board-identity│  │ atlify-board-protocol│  │ atlify-board-storage  │  │  │
│  │  │ Ed25519 keys,     │  │ Canonical CBOR,   │  │ SQLite + FTS5      │  │  │
│  │  │ delegations, E2E  │  │ BLAKE3 IDs, HLC,  │  │ causal DAG log +   │  │  │
│  │  │ AEAD keys, invites│  │ AuthZ verifier    │  │ Kahn materializer  │  │  │
│  │  └───────────────────┘  └───────────────────┘  └────────────────────┘  │  │
│  │  ┌───────────────────┐  ┌───────────────────┐  ┌────────────────────┐  │  │
│  │  │ atlify-board-network │  │ atlify-board-sync    │  │ atlify-board-daemon   │  │  │
│  │  │ Iroh 1.7 Endpoint │  │ /atlify-board/sync/1 │  │ Standalone Mode 3  │  │  │
│  │  │ iroh-gossip 0.103 │  │ Anti-entropy DAG  │  │ headless / blind   │  │  │
│  │  │ iroh-blobs 0.105  │  │ /atlify-board/quorum │  │ persistent replica │  │  │
│  │  └─────────┬─────────┘  └─────────┬─────────┘  └────────────────────┘  │  │
│  └────────────┼──────────────────────┼────────────────────────────────────┘  │
└───────────────┼──────────────────────┼───────────────────────────────────────┘
                │ Encrypted QUIC (Iroh)│
                ▼                      ▼
       Other Authorized atlify-board Peers & Optional Blind Persistent Replicas
```

## Crate Decomposition

| Crate | Responsibility |
| --- | --- |
| `atlify-board-identity` | Persistent Ed25519 keys, scoped capability delegations, Argon2id encrypted backups, dual-signed key rotation, `XChaCha20-Poly1305` + `HKDF-SHA256` E2E encryption, X25519 key sealing, signed `ab1_...` invitation tickets |
| `atlify-board-protocol` | Canonical RFC 8949 CBOR signed events, BLAKE3 event/message/attachment IDs, Hybrid Logical Clock (HLC), `WireEnvelope` (`Plaintext` / `Encrypted`), independent signature & RBAC authorization |
| `atlify-board-storage` | Bundled SQLite + FTS5 causal DAG store, orphan quarantine & promotion, deterministic Kahn-heap state materializer (100% rebuildable), arrival-order monotonic `local_seq` cursors, `StrictDrop` revocation, blind ciphertext-only replica storage |
| `atlify-board-network` | Real Iroh 1.7 `Endpoint` + `Router`, configurable relay (`default`, custom URL, `disabled`) & discovery (`public`, `local-only`), `iroh-gossip` 0.103 pubsub, `iroh-blobs` 0.105 content-addressed blob storage |
| `atlify-board-sync` | Custom `/atlify-board/sync/1` durable DAG reconciliation (signed handshake, head/ID diff, missing-parent pull) + `/atlify-board/quorum/1` Raft-style majority-quorum task lease consensus |
| `atlify-board-core` | In-process `BoardEngine` unifying all Board domain workflows + authenticated local Axum HTTP/SSE API (`serve_node`) + typed `NodeClient` with `<storage>/node.json` auto-discovery |
| `atlify-board-daemon` | Standalone headless daemon binary for Mode 3 always-online / blind persistent replicas |
| `atlify-board-cli` | Single native `atlify-board` CLI binary for both P2P management and Board collaboration (`--json` ready for autonomous AI agents) |
| `atlify-board-ui` | Native GPU-accelerated desktop Inspector (`atlify-board-ui`) built with Zed GPUI + Longbridge GPUI Kit (Light & Dark themes, 3-column Board layout, Tasks, Inbox, Thread pane, Invite/Join Settings, deterministic headless `#[gpui_kit::test]` tests) |

## Architectural Decisions

- [ADR-002](docs/decisions/ADR-002-causal-dag-event-sourcing-over-custom-sync.md) — Signed causal-DAG event sourcing & custom `/atlify-board/sync/1` anti-entropy over `iroh-docs`
- [ADR-003](docs/decisions/ADR-003-cryptographic-identity-authz-and-e2e-encryption.md) — Ed25519 identity, delegations, E2E `XChaCha20-Poly1305` encryption, revocation & key rotation
- [ADR-004](docs/decisions/ADR-004-distributed-tasks-optimistic-and-strict-quorum.md) — Explicit Optimistic vs. Strict majority-quorum distributed task consistency
- [ADR-005](docs/decisions/ADR-005-cursors-ordering-and-conformance-mapping.md) — Causal DAG ordering + monotonic arrival-order `local_seq` cursors (late events never skipped)
- [ADR-006](docs/decisions/ADR-006-pure-rust-core-cli-and-gpui-inspector.md) — 100% Pure-Rust rewrite with Zed GPUI + Longbridge GPUI Kit desktop Inspector
