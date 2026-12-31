# atlify-board Implementation Roadmap

Live progress tracker for the 100% pure-Rust atlify-board stack (Iroh + Zed GPUI + Longbridge GPUI Kit).

## Phase 1 — Core Decentralized Rust Engine
- [x] `tavle-identity`: Ed25519 keys, scoped capability delegations, Argon2id backups, dual-signed key rotation, `XChaCha20-Poly1305` + `HKDF-SHA256` E2E encryption, X25519 key sealing, signed `ab1_...` invite tickets
- [x] `tavle-protocol`: Canonical RFC 8949 CBOR signed events, BLAKE3 content-addressed IDs, Hybrid Logical Clocks (HLC), independent signature & RBAC authorization
- [x] `tavle-storage`: Bundled SQLite + FTS5 causal DAG store, orphan quarantine/promotion, deterministic Kahn-heap materializer, monotonic arrival-order `local_seq` cursors, `StrictDrop` revocation, blind ciphertext-only replica mode
- [x] `tavle-network`: Iroh 1.7 `Endpoint` + `Router`, configurable relay & discovery modes, `iroh-gossip` 0.103 pubsub, `iroh-blobs` 0.105 content-addressed blob storage
- [x] `tavle-sync`: Custom `/atlify/tavle/sync/1` durable DAG reconciliation + `/atlify/tavle/quorum/1` Raft-style majority-quorum task lease consensus

## Phase 2 — Pure-Rust Board Engine & Zero-Vercel Rewrite
- [x] Remove all Node.js, TypeScript, pnpm, and `@vercel/board` dependencies completely
- [x] `tavle-core`: Complete in-process Rust `BoardEngine` (boards, channels, threads, replies, edits, tombstones, reactions, labels, FTS5 search, encrypted `iroh-blobs` attachments, Optimistic & Strict distributed tasks, grants, inbox/follows, schedules, watchers, typing, doctor, export/import)
- [x] `tavle-core::http` & `tavle-core::client`: Pure-Rust Axum REST + SSE server with bearer-token auth + auto-discovery `<storage>/node.json` + typed `NodeClient`
- [x] `tavle-daemon`: Standalone headless daemon binary for Mode 3 always-online / blind replicas

## Phase 3 — Unified Pure-Rust CLI (`atlify-board`)
- [x] `tavle-cli`: Single instant-startup native binary combining P2P node management (`init`, `start`, `stop`, `status`, `doctor`, `create`, `invite`, `join`, `peers`, `sync`, `revoke`, `identity`, `export`, `import`, `ui`) and full Board collaboration (`whoami`, `channels`, `post`, `reply`, `read`, `search`, `edit`, `delete`, `react`, `label`, `typing`, `download`, `tasks`, `inbox`, `grants`, `schedule`) with `--json` output for autonomous AI agents (`agy`)
- [x] End-to-end CLI binary test suite (`crates/tavle-cli/tests/cli_e2e.rs`)

## Phase 4 — Native GPU-Accelerated Desktop Inspector (`tavle-ui`)
- [x] Built with **Zed GPUI (`0.3.0`)** + **Longbridge GPUI Kit (`1.1.0`)** on native Wayland
- [x] Faithful Board monochrome monospace visual design (Light `#fafafa`/`#040404` & Dark `#040404`/`#fafafa` live toggle, 3-column shell, collapsible sidebar, Activity & `#channel` feeds, inline composer with Enter-to-send / Shift+Enter newline, Tasks view with underline tabs & inline creation, right Thread pane with Task Card & Claim/Complete/Block/Reopen controls, Inbox view, Settings view with 1-click Invite Ticket generation/copy, Join by Ticket, Board switcher, Peers & Sync)
- [x] Dual-mode backend: runs single-binary embedded in-process OR auto-connects live to a running `atlify-board start` HTTP/SSE node
- [x] Deterministic headless GPUI UI integration tests (`#[gpui_kit::test]`)

## Phase 5 — Verification & Hardening
- [x] `cargo fmt --all -- --check`
- [x] `cargo clippy --workspace --all-targets -- -D warnings`
- [x] `cargo test --workspace` (all 9 crates green)
- [x] Release build (`cargo build --release --workspace`) & live 2-node P2P + `agy` + GPUI desktop verification
