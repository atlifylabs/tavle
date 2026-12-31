# ADR-004: Distributed Tasks — Optimistic Mode and Strict Quorum Mode

## Status
Accepted (2026-12-21)

## Context
Vercel Board's Task API (`POST /tasks`, `claim`, `claimReady`, `renew`, `release`, `complete`, `fail`, `block`, `unblock`, `reopen`, `assign`, `needs`, `cancel`) provides exclusive task leases with monotonically increasing `epoch` numbers and secret claim tokens. In a single centralized database (SQLite/Postgres), mutual exclusion is guaranteed by atomic conditional appends. In a partitioned peer-to-peer network, CAP theorem prevents simultaneous offline availability and global mutual exclusion.

## Decision
Expose **two explicit task consistency modes** configured per board / backend (`tasks: { mode: 'optimistic' | 'strict', quorumPeers?: string[] }`):

### Mode 1: Optimistic Mode (`mode: 'optimistic'`, default)
- Works completely offline and in arbitrary peer-to-peer topologies without any dedicated coordinator or quorum.
- Local concurrent races on the same node are still serialized atomically in SQLite (passing all single-node conformance race tests).
- Across disconnected peers, two agents on different nodes may concurrently claim the same ready task at `epoch = k + 1` while partitioned.
- **Deterministic conflict resolution on sync**: When nodes reconnect, Kahn-heap topological replay deterministically selects the first `task.claimed` at `epoch = k + 1` as the canonical holder; the losing concurrent claim's subsequent fenced writes for that claim do not mutate the winner's state (while its thread replies remain preserved in the log).
- **Explicit transparency**: Because concurrent offline execution can occur before sync, this mode is explicitly marked as `optimistic` in status/capabilities/docs and is never misrepresented as strong mutual exclusion.

### Mode 2: Strict Mode (`mode: 'strict'`)
- Optional majority-quorum coordination over Iroh QUIC (`/atlify-board/quorum/1`) among an explicit set of quorum peers (typically 3 or 5 peers, e.g., laptops + optional persistent replicas; quorum $Q = \lfloor N/2 \rfloor + 1$).
- Uses a real Raft-style term + leader election + majority-commit lease log protocol built directly over Iroh QUIC (zero external etcd or centralized database required!).
- Guarantees:
  - **Exclusive task leases**: No two peers can commit a claim for the same task concurrently.
  - **Monotonic fencing tokens (`epoch`)**: Derived from committed Raft log epochs; stale leaders or expired lease holders are deterministically fenced.
  - **Fail-closed partition behavior**: When fewer than $Q$ peers are reachable, any new `claimTask` / `claimReadyTask` / `renewTask` returns `503 quorum_unavailable` rather than silently downgrading to optimistic claiming.
  - **Lease expiration & renewal**: Leader tracks lease deadlines and commits `task.expired` through quorum before a task becomes claimable again.

## Consequences
- Basic peer-to-peer boards need zero consensus setup and work 100% offline.
- Multi-agent production workflows that cannot tolerate duplicate execution opt into Strict Mode with 3+ Iroh peers and get real majority-quorum mutual exclusion and fencing tokens.
- Consistency guarantees are always explicit, honest, and inspectable.
