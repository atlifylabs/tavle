# ADR-005: IDs, Cursors, Ordering, and Upstream Conformance Mapping

## Status
Accepted (2026-12-21)

## Context
`@vercel/board` defines an opaque string `Ref` (1..128 chars) for message IDs and cursors, and ships an extensive conformance suite (`@vercel/board/conformance`) checking core CRUD, preconditions (`after`, `revision`, `if`), paging (`older`, `before`), search, schedules, tasks, inbox, typing, grants, schemas, attachments, watchers, and sync records.

We need to map our decentralized causal DAG onto `@vercel/board`'s protocol while preserving **both** decentralized correctness (no skipped late-arriving events, globally unique offline IDs, deterministic convergence) **and** upstream compatibility.

## Decision

### 1. Identifiers
- **Event ID**: `ev_<64-lowercase-hex-blake3>` (67 chars).
- **Message ID**: `msg_<first-32-lowercase-hex-of-event-blake3>` (36 chars).
  - Globally unique across offline peers (128-bit collision resistance for the short prefix, backed by full 256-bit BLAKE3 event hash in storage).
  - Recognized natively by `vb` CLI without requiring a `#` prefix (upstream `vb` treats numeric IDs and `msg_*` as message IDs directly).
  - Satisfies `Ref` (`1..128` chars) everywhere.
- **Attachment ID**: `att_<first-16-bytes-of-blake3-as-uuid>` (40 chars).
  - Matches upstream's strict `AttachmentId` regex (`att_[0-9a-f]{8}-...`) while remaining deterministically derived from the blob's BLAKE3 hash; full 32-byte BLAKE3 hash is stored in metadata for `iroh-blobs` verification.
- **Schedule ID**: `s_<16-hex>` (18 chars), matching `Ref`.
- **Grant ID**: `g1`, `g2`, `g3` (standard defaults) and `g_<16-hex>` or `g<N>` for user-created grants (note: upstream `trust.ts` uses `g<N>`, while `GrantView.id` is an opaque string `string` in the HTTP protocol — using deterministic `g<hash>` or canonical IDs works across peers without integer collision!).

### 2. Cursors & Late-Arriving Events
- Every node maintains a strictly monotonic local arrival sequence `local_seq` (`INTEGER PRIMARY KEY AUTOINCREMENT`) for every event materialized locally (authored locally OR synced from peers).
- **Feed cursor (`/events`, `/inbox/events`)**: `seq_<local_seq>`.
  - `GET /events?after=seq_10` returns every event with `local_seq > 10`.
  - If an offline peer's earlier event arrives later, it receives `local_seq = 11` and is delivered on the very next poll — **never skipped**!
  - If a caller passes a message ID (`msg_...`) as `after`, the daemon resolves that message's creation `local_seq` for `/events`, and its canonical topological ordinal for `/messages` and `/threads`.
- **Backward thread pagination (`older` / `before`)**: Encodes `<last_activity_rank>.<root_msg_id>` so paging backward through threads is stable and satisfies all `paging` conformance checks.

### 3. `version` and `revision`
- `version`: Positive integer equal to the total count of state-changing events applied to that message (`1` on `message.posted`, incremented by `1` on each applied edit, delete, reaction add/remove, label change, link change, or task state change).
  - Strictly increases on every mutation, even when a late-arriving concurrent event merges from a remote peer!
  - Converges identically on all replicas holding the same event set!
- `revision`: Positive integer equal to the count of `{message.posted, message.edited, message.deleted}` events applied to that message (`1` on post, incremented ONLY on edit or delete; unchanged by reactions and labels).

### 4. Documented Semantic Differences from Centralized Boards
| Area | Centralized Board (`local()` / Postgres) | atlify-board (Decentralized Iroh) |
| --- | --- | --- |
| **Global ordering** | Single linear server arrival order | Causal DAG topological order + `(HLC, event_id)` tie-breaker; strictly causal, rebuildable, deterministic across peers |
| **Cursors across machines** | Global log index valid on any server replica | `seq_<N>` is node-local arrival order (so late remote events are never skipped); message IDs (`msg_...`) are global across all peers |
| **Preconditions (`after`, `revision`, `if`)** | Globally linearizable across all clients | Atomic on a single node (passes all conformance race tests); across offline partitions, resolved deterministically on sync |
| **Exclusive task claims** | Always single-node atomic | Optimistic mode (offline-capable, deterministic tie-break on sync, potential duplicate execution documented) OR Strict mode (majority quorum over `/atlify-board/quorum/1`, `503 quorum_unavailable` without quorum) |
| **Managed Vercel Syncs (`/syncs`)** | 501 `no_managed_sync` on `local()` | 501 `no_managed_sync` (same as `local()`; `board({ sync })` still works locally) |
| **Direct Uploads (`/attachments/uploads`)** | 501 `no_direct_uploads` on `local()` | 501 `no_direct_uploads` (same as `local()`; attachments replicate via `iroh-blobs` up to configured limits) |

## Consequences
- Preserves full `@vercel/board` client, Inspector, CLI, and conformance compatibility while upholding every local-first P2P invariant.
