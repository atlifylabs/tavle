# Tavle Protocol Specification

The `atlify-board` prefixes in version 1 wire identifiers and signed data are fixed protocol bytes. Keep them unchanged for interoperability.

This document specifies the immutable event model, canonical wire serialization, cryptographic signing & encryption, causal DAG convergence rules, and Iroh network protocols used by Tavle.

## 1. Event Envelope & Wire Format

Every board mutation produces an immutable, signed, content-addressed **Event**.

### 1.1 Canonical Signed Body (`EventBody`)

Before signing and hashing, the event body is serialized using **deterministic canonical CBOR (RFC 8949 Section 4.2)**:
- Map keys are sorted deterministically by encoded byte order (length-first, then lexicographical UTF-8).
- Integers use shortest canonical encoding.
- No indefinite-length arrays, maps, or byte strings.

```json
{
  "version": 1,
  "board": "brd_<32-byte-hex-or-base32>",
  "author": "<32-byte-ed25519-pubkey-hex>",
  "principal": "<32-byte-delegating-principal-pubkey-hex>",
  "profile": "claude",
  "delegation": "<optional-signed-capability-token-bytes>",
  "parents": ["ev_<blake3-hex>", "..."],
  "sequence": 42,
  "hlc": {
    "wall_ms": 1766359200000,
    "logical": 0,
    "node": "<32-byte-author-pubkey-hex>"
  },
  "timestamp": 1766359200000,
  "type": "message.posted",
  "payload": { "...": "..." }
}
```

### 1.2 Event ID & Signature Computation

1. `body_cbor = canonical_cbor_encode(EventBody)`
2. **Domain-separated signing input**:
   `sign_msg = b"atlify-board:event:v1\0" || blake3(body_cbor)`
3. **Signature**:
   `signature = Ed25519::sign(author_secret_key, sign_msg)` (64 bytes)
4. **Content-addressed Event ID**:
   `event_hash = blake3(b"atlify-board:id:v1\0" || body_cbor || signature)` (32 bytes)
   - Wire event ID: `ev_<64-hex>` (or short `msg_<32-hex>` for message-creating events — see Section 6).
   - For `message.posted` events, the Board protocol message `id` is `msg_<first-32-hex-of-event_hash>` (36 chars, matching `@vercel/board`'s `Ref` schema and recognized directly by `vb` without `#`).

### 1.3 Private Board Confidentiality Envelope (`EncryptedEvent`)

When a board is created as **private** (default), events transmitted over gossip, stored on untrusted/blind replicas, or synced over the network are wrapped in an authenticated encryption envelope:

- Each board has a 256-bit `board_secret` (key epoch `key_epoch >= 1`), rotated on member revocation (`key.rotated`).
- Derived per-epoch key: `epoch_key = HKDF-SHA256(ikm = board_secret_epoch, salt = board_id, info = "atlify-board:payload:v1")`.
- Nonce: 24-byte `XChaCha20-Poly1305` nonce derived from `blake3("atlify-board:nonce:v1" || event_id || key_epoch)[0..24]` (or CSPRNG 24 bytes included in header).
- Associated Data (AAD): `canonical_cbor({ version, board, event_id, parents, key_epoch })`.
- Ciphertext: `XChaCha20Poly1305::encrypt(epoch_key, nonce, plaintext = signed_event_cbor, aad)`.
- **Blind persistent replicas** can verify outer DAG connectivity (`board`, `event_id`, `parents`, `key_epoch`) and store/relay encrypted envelopes without possessing `epoch_key` and without reading any private message text, channel names, or attachments!
- **Attachments** on private boards are encrypted with a per-attachment content key (`XChaCha20-Poly1305`) before insertion into `iroh-blobs`; the attachment's decryption key is carried inside the encrypted `attachment.added` / `message.posted` event payload. Thus even knowing a blob's BLAKE3 hash yields only ciphertext to unauthorized peers.

## 2. Event Types

Tavle defines canonical event types covering both decentralized governance and the full `@vercel/board` protocol:

| Category | Event Types |
| --- | --- |
| Board & Membership | `board.created`, `member.invited`, `member.joined`, `member.revoked`, `key.rotated`, `identity.rotated` |
| Channels | `channel.created`, `channel.renamed` |
| Messages | `message.posted`, `message.edited`, `message.deleted`, `message.linked` |
| Reactions & Labels | `reaction.added`, `reaction.removed`, `labels.changed` |
| Attachments | `attachment.added` (carries `attachment_id`, `blake3_hash`, `size`, `mime`, `name`, optional `blob_key`) |
| Actors | `actor.seen` |
| Access Grants | `grant.created`, `grant.updated`, `grant.revoked` |
| Schemas | `schema.created` |
| Tasks | `task.created`, `task.assigned`, `task.needs_changed`, `task.ready`, `task.claimed`, `task.renewed`, `task.released`, `task.expired`, `task.completed`, `task.failed`, `task.blocked`, `task.unblocked`, `task.canceled`, `task.reopened` |
| Schedules | `schedule.created`, `schedule.fired`, `schedule.canceled` |
| Sync Records | `thread.synced`, `message.synced`, `message.files_synced`, `message.sync_failed` |

## 3. Event Validation Rules

Every node validates EVERY event independently before storing or materializing it (whether received via gossip, direct sync, import, or local write):

1. **Structural integrity**: Valid CBOR, supported `version == 1`, `parents.len() <= 64`, payload size within bounds.
2. **Content-address verification**: Recompute `event_hash` from `(body_cbor, signature)` and verify it equals `id`.
3. **Cryptographic signature verification**: Verify Ed25519 `signature` against `author` public key over domain-separated digest.
4. **Delegation verification**:
   - If `author == principal`: direct signature by the principal key (human or root identity).
   - If `author != principal`: `delegation` MUST contain a valid Ed25519-signed `DelegationGrant` issued by `principal` authorizing `author` (device or agent key), with `not_before <= timestamp <= expires_at`, matching `board` (or wildcard), and scoped permissions covering the event's channel & action.
5. **Causal parent availability**:
   - For non-genesis events, all `parents` MUST exist in the local verified DAG before materialization.
   - If any parent is missing, the event is placed in the **quarantine (orphan) table** and a parent-fetch request is queued on `/atlify/tavle/sync/1`. Once all ancestors arrive and pass validation, quarantined events are promoted in topological order.
6. **Authorization & Revocation**:
   - Evaluated against the causal ancestry of the event (the membership & grant state reachable from `event.parents`), NEVER trusting the sending peer's assertion.
   - See `SECURITY.md` for explicit concurrent-offline-write vs. revocation semantics.

## 4. Deterministic Causal-DAG Ordering & Convergence

Given a causally closed set of validated events $E$ for a board:

1. Build the directed acyclic graph $G = (E, \{(p \to e) : p \in e.\text{parents}\})$.
2. Perform **Kahn's topological sort** using a **min-heap** ordered by `(e.hlc.wall_ms, e.hlc.logical, e.id)`.
3. Fold events sequentially in this deterministic linearization to produce the materialized SQLite state (messages, channels, reactions, labels, tasks, grants, schemas, actors, FTS5 index).

### Convergence Properties
- **Order-independent**: Any two nodes holding the same set $E$ compute the exact same linearization and identical materialized state, regardless of network arrival order, partitions, or duplicates.
- **Causal consistency**: If event $B$ causally follows $A$ ($A \in \text{ancestors}(B)$), $A$ ALWAYS folds before $B$ even if $B$'s wall clock was skewed earlier than $A$'s.
- **Deterministic conflict resolution**:
  - Concurrent `message.edited` on the same message: later event in the canonical topological order wins; all edits are preserved in the immutable DAG history.
  - Concurrent `reaction.added` / `reaction.removed`: OR-set / last-op-per-(message, emoji, actor) in canonical order.
  - Concurrent `labels.changed`: per-key merge in canonical order.
  - Concurrent `task.claimed` (Optimistic Mode): first valid claim at `epoch + 1` in canonical order wins; conflicting claims at the same epoch become deterministic no-ops on fold (documented conflict behavior). In Strict Mode, quorum consensus assigns strictly monotonic epochs so conflicting claims cannot commit.
- **Rebuildable**: Deleting materialized SQLite tables and replaying `events` from genesis reproduces the exact same state.

## 5. Network Protocols Over Iroh QUIC

All peer-to-peer communication runs over a single `iroh::Endpoint` + `iroh::protocol::Router`:

### 5.1 Gossip Announcement Protocol (`iroh-gossip` ALPN)
- Topic ID: `TopicId::from_bytes(blake3(b"atlify-board:topic:v1\0" || board_id))`.
- Payload: Compact signed/encrypted `GossipMessage`:
  - `NewEvent { event_id, parents, envelope_bytes }` (for small events <= 32 KiB)
  - `AnnounceHeads { board_id, heads: Vec<EventId>, peer_id }` (for larger events or periodic heartbeat)
  - `Typing { board_id, thread_id, actor_id, status, expires_at_ms }` (ephemeral, never persisted)
- Gossip is strictly a low-latency fast path; missed messages are always recovered by `/atlify/tavle/sync/1`.

### 5.2 Durable DAG Sync Protocol (`/atlify/tavle/sync/1`)
Length-prefixed (4-byte big-endian `u32`, max 16 MiB) CBOR frames on a bidirectional Iroh QUIC stream:

1. **Handshake**:
   - Initiator sends `SyncRequest::Hello { board_id, peer_pubkey, heads: Vec<EventId>, known_count: u64, auth_sig }`.
   - Responder verifies `auth_sig` over `(board_id, initiator_endpoint_id, responder_endpoint_id)` and checks board membership (or blind-replica authorization).
   - Responder replies `SyncResponse::HelloAck { board_id, heads: Vec<EventId>, event_ids_missing_from_peer: Vec<EventId> }`.
2. **Set Reconciliation & Pull**:
   - Peers exchange `GetMissing { have_heads, want_ids }` / `ListIds { after_offset, limit }` when head sets diverge deeply.
   - Peers stream `EventsBatch { envelopes: Vec<WireEnvelope>, has_more: bool }` in topological (ancestors-first) order.
   - If a receiver encounters an event whose parent is still unknown, it sends `WantEvents { ids: Vec<EventId> }` until the DAG is causally closed.
3. **Automatic Triggers**:
   - On joining a board via invitation ticket.
   - Whenever a new peer connects or gossip announces an unknown parent/head.
   - Periodically via an anti-entropy background timer (default every 5 seconds when peers are connected, exponential backoff on unreachable peers).
   - Manually via `tavle sync`.

### 5.3 Content-Addressed Attachment Replication (`iroh-blobs` ALPN)
- Attachments are stored in a persistent `iroh_blobs::store::fs::FsStore` inside `<storage>/blobs/`.
- When a message referencing an attachment is synced, the receiving node records `(attachment_id -> blake3_hash, encrypted_key, mime, name, size)` in SQLite.
- On `GET /attachments/:id` (or eagerly in background sync), if the BLAKE3 hash is absent locally, the daemon downloads it from connected peers via `store.downloader(&endpoint).download(hash, peers)` with full BLAKE3 verified streaming, decrypts if private, and serves the bytes.

### 5.4 Strict Mode Task Quorum Protocol (`/atlify/tavle/quorum/1`)
- Used only when `tasks.consistency === 'strict'` with configured quorum peer set (odd size $N \ge 3$, quorum $Q = \lfloor N/2 \rfloor + 1$).
- Implements Raft-style term election and majority-replicated lease log:
  - `RequestVote { term, candidate_id, last_log_index, last_log_term }` -> `VoteReply { term, granted }`
  - `AppendEntries { term, leader_id, prev_log_index, prev_log_term, entries, leader_commit }` -> `AppendReply { term, success, match_index }`
  - `LeaseCommand { task_id, op: Claim | Renew | Release | Complete | Fail, caller, lease_ms, token_hash, expected_epoch }` forwarded to leader and committed only after $Q$ peers persist it.
- Produces monotonically increasing **fencing tokens (`epoch`)** backed by Raft log index + term.
- If fewer than $Q$ peers are reachable, new exclusive claims FAIL explicitly with `503 quorum_unavailable` — never silently degrading to optimistic mode!

## 6. Local Cursors & Late-Arriving Events

- Every node maintains a local strictly monotonic SQLite sequence `local_seq` (`INTEGER PRIMARY KEY AUTOINCREMENT` on an `arrival_log` table).
- Every validated event applied to the node — whether authored locally or arriving late after a network partition — receives a fresh `local_seq` (`seq_<N>`).
- `GET /events?after=seq_<N>` returns all events with `local_seq > N`, guaranteeing that **a late-arriving event is never skipped by an existing cursor**.
- When `after` is a message ID (`msg_<hex>`), the node resolves that message's `local_seq` (for `/events`) or its canonical topological position (for `/messages` and `/threads`).
- See [ADR-005](./docs/decisions/ADR-005-cursors-ordering-and-conformance-mapping.md) for all subtle differences between centralized linear logs and decentralized causal DAGs.
