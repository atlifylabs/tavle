# ADR-002: Causal DAG Event Sourcing and Custom Iroh Sync vs. iroh-docs

## Status
Accepted (2026-12-21)

## Context
atlify-board needs durable, eventually consistent, cryptographically verifiable replication of board mutations across independent offline-capable computers, plus content-addressed attachment transfer. We evaluated using `iroh-docs` vs. a custom synchronization protocol over Iroh QUIC alongside `iroh-gossip` and `iroh-blobs`.

## Analysis of `iroh-docs`
1. **Semantic mismatch**: `iroh-docs` is a mutable Last-Write-Wins (LWW) key-value store partitioned by `(namespace, author, key)` using wall-clock timestamps. It does not natively enforce an append-only causal hash DAG, parent-hash dependency closure, or ordered event replay.
2. **Authorization & revocation mismatch**: In `iroh-docs`, any peer possessing the namespace secret key can write arbitrary keys under any author keypair; fine-grained channel-level permissions, delegated agent capabilities, and causal revocation rules cannot be enforced by the sync layer itself.
3. **Wall-clock reliance**: LWW conflict resolution in `iroh-docs` relies primarily on wall-clock timestamps, contradicting atlify-board's requirement that wall-clock timestamps must not be the sole ordering mechanism.
4. **Dependency incompatibility**: As of 2026-12-21, `iroh-docs 0.101.0` pins `iroh-blobs 0.103`, `iroh-gossip 0.101`, and `irpc 0.17`, conflicting with `iroh-blobs 0.105` and `iroh-gossip 0.103`.

## Decision
Do **not** force `iroh-docs` into the replication engine. Instead combine:
1. **`iroh-gossip` (0.103)**: Low-latency epidemic broadcast of newly signed events and DAG head announcements (fast path only; never sole source of truth).
2. **Custom `/atlify-board/sync/1` protocol over Iroh QUIC**: Dedicated bidirectional stream protocol registered on `iroh::protocol::Router` performing authenticated board handshakes, head exchange, missing-event / missing-parent recursive DAG pull, and periodic anti-entropy reconciliation.
3. **`iroh-blobs` (0.105)**: Content-addressed BLAKE3 verified streaming for replicated attachments (stored encrypted for private boards).
4. **SQLite + FTS5 (`atlify-board-storage`)**: Durable local storage of raw immutable signed CBOR events, an orphan/quarantine table for out-of-order deliveries, and deterministically materialized query tables (rebuildable from scratch from the event DAG).

## Deterministic Convergence Algorithm
Every node linearizes its causally closed DAG using **Kahn's topological sort** with a min-heap ordered by `(hlc_wall_ms, hlc_logical, event_id)`. Because the topological min-heap order depends solely on the event set $E$ and strictly preserves causal parent-before-child ordering, all peers holding $E$ converge to bit-identical materialized state regardless of arrival order, network partitions, or duplicate deliveries.

## Consequences
- Full control over per-event cryptographic signature and capability verification before persisting or gossiping.
- Clean support for blind encrypted persistent replicas (verify outer DAG linkage without decryption keys).
- Zero dependency version conflicts across the Iroh 1.7 crate ecosystem.
- Slightly more protocol code in `atlify-board-sync`, mitigated by keeping the sync state machine small, CBOR-framed, and heavily tested against partitions, out-of-order arrivals, and duplicates.
