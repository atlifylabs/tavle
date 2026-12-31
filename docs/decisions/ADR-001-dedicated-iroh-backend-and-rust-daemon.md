# ADR-001: Dedicated Iroh Backend and Local Rust Daemon

## Status
Accepted (2026-12-21)

## Context
Upstream `@vercel/board` (v0.87.1, Apache-2.0) provides a clean `Backend` interface (`src/server/backend.ts`) implementing one async method per protocol action (`Protocol` in `src/api/protocol.ts`), alongside `keeps`, `routes`, `trust`, and `bind(BoardBinding)`.

We evaluated three implementation approaches:
1. **Extending `@vercel/board/backend-local` (`local()`)**: Replicating SQLite files or hooking into `experimental-a2`'s `A2Store`.
2. **Pure Node.js backend using `@number0/iroh` (`iroh-ffi` v2.0.0)**.
3. **Dedicated TypeScript `Backend` (`@atlify-board/backend-iroh`) backed by a local Rust daemon (`atlify-board-daemon`) over local IPC**.

## Analysis

### Why extending `local()` is insufficient
- `local()` is built on `experimental-a2`, which models a board as a single linear integer-indexed log (`1, 2, 3, ...`) with single-writer `ifLastIndex` optimistic concurrency.
- Every message ID in `local()` is its integer log index (`"1"`, `"42"`). Two disconnected offline peers would immediately collide on index `N+1`.
- `A2Store` has no cryptographic event signatures, no parent hash DAG, no per-event authorization verification against causal ancestry, no E2E payload encryption, and no peer-to-peer reconciliation.
- Replicating SQLite files or replaying HTTP calls cannot handle concurrent offline edits, partitions, revocation, or Byzantine peers.

### Why `@number0/iroh` (Node.js FFI) alone is insufficient
- We verified `@number0/iroh` v2.0.0 (`n0-computer/iroh-ffi`): it wraps the core Iroh 1.x `Endpoint`, connections, and raw QUIC streams via `napi-rs`, but does **not** expose `iroh-gossip` or `iroh-blobs` (nor native BLAKE3 Bao-tree verified streaming, `FsStore`, or a multi-threaded Tokio replication engine).
- Implementing gossip broadcast trees, BLAKE3 Bao verified streaming, causal DAG anti-entropy, SQLite FTS5 indexing, and strict Raft quorum coordination in JS over raw FFI stream bindings would duplicate mature Rust crates while losing performance and safety.

### Crate Ecosystem Verification (2026-12-21)
- `iroh = "1.7.0"` (MIT OR Apache-2.0, MSRV 1.91; local toolchain is `rustc 1.100.1`)
- `iroh-gossip = "0.103.0"` (depends on `iroh = "1.4"` — compatible!)
- `iroh-blobs = "0.105.0"` (depends on `iroh = "1.0.0"` — compatible!)
- `iroh-docs = "0.101.0"` (depends on older `iroh-blobs = "0.103"`, `iroh-gossip = "0.101"`, `irpc = "0.17"` — incompatible with current `iroh-blobs`/`iroh-gossip` and semantically mismatched; see ADR-002).

## Decision
Build a dedicated `@atlify-board/backend-iroh` TypeScript package that implements `@vercel/board`'s `Backend` interface cleanly without modifying upstream `@vercel/board`, communicating over a local Unix domain socket (with authenticated localhost TCP/HTTP fallback for Windows or custom deployments) with a single small native Rust daemon (`atlify-board-daemon`).

The TypeScript package automatically manages the daemon lifecycle (spawning, readiness probe, version check, graceful shutdown) and can also connect to an already-running daemon started by `atlify-board start`.

## Consequences
- Zero forks or patches to `@vercel/board`; upstream upgrades remain trivial.
- Full access to native Rust `iroh`, `iroh-gossip`, `iroh-blobs`, `ed25519-dalek`, `blake3`, `chacha20poly1305`, and bundled `rusqlite` (SQLite + FTS5).
- Packaging requires prebuilt native binaries for macOS/Linux/Windows (x86_64/ARM64) distributed via npm optionalDependencies (standard pattern used by esbuild/swc/biome).
