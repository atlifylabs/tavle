# atlify-board Security & Threat Model

This document describes the cryptographic primitives, trust boundaries, authorization model, revocation semantics, and threat mitigations implemented across atlify-board.

---

## 1. Cryptographic Primitives

All cryptography relies exclusively on audited, established Rust implementations:

| Concern | Primitive | Crate |
|---|---|---|
| Identity & Event Signing | Ed25519 | `ed25519-dalek` |
| Peer-to-Peer Transport | QUIC + TLS 1.3 (public-key EndpointId auth) | `iroh` 1.7 |
| Content Addressing | BLAKE3 | `blake3` |
| Private Event & Blob Encryption | XChaCha20-Poly1305 AEAD | `chacha20poly1305` |
| Key Derivation | HKDF-SHA256 | `hkdf` + `sha2` |
| Directed Board Key Sealing | X25519 ECDH (converted from Ed25519 via `curve25519-dalek`) + XChaCha20-Poly1305 | `x25519-dalek` |
| Identity Backup Encryption | Argon2id + XChaCha20-Poly1305 | `argon2` |
| Local Node HTTP/IPC Auth | Per-run CSPRNG bearer token (`x-atlify-board-token` / `Authorization: Bearer`) | `rand` + `axum` |

---

## 2. Trust Boundaries & Adversarial Assumptions

### 2.1 Zero-Trust Peer Replication
- **Never trust a peer simply because it is connected.** Every incoming `WireEnvelope` (whether received via `iroh-gossip`, `/atlify-board/sync/1`, or offline `atlify-board import`) is independently decrypted, content-hash verified (`BLAKE3`), Ed25519 signature verified, delegation verified, and authorized against the board's causal membership and channel grant state before it can affect any materialized table.
- Tampered ciphertexts fail Poly1305 authentication immediately; tampered plaintext signatures fail Ed25519 verification immediately.

### 2.2 Transport vs. At-Rest Confidentiality (Untrusted Relays & Blind Replicas)
- **Iroh Relays** only forward opaque QUIC TLS 1.3 packets when direct UDP hole-punching is blocked. They hold zero board keys and store zero data.
- **Blind Persistent Replicas (`blind: true`)** store `WireEnvelope::Encrypted` bytes and encrypted `iroh-blobs` chunks to provide asynchronous offline availability without possessing any `BoardKeyEpoch` secret. A compromised blind replica learns only event counts, DAG parent graph structure, and ciphertext sizes — never message text, channels, labels, authors, or attachment contents.

### 2.3 Local IPC & Desktop Inspector Defenses
- **Local Node HTTP/SSE & Daemon IPC**:
  - `atlify-board start` binds exclusively to `127.0.0.1` (never `0.0.0.0`) and requires a per-run CSPRNG bearer token (`x-atlify-board-token` or `Authorization: Bearer`) on every API and SSE request.
  - On Unix, standalone `atlify-board-daemon` binds a mode `0600` Unix Domain Socket (`<storage>/daemon.sock`) AND requires a per-run random `x-atlify-board-token` on every request (including the localhost TCP fallback).
  - Identity files (`identity.json`) and local node discovery files (`<storage>/node.json`) are created with `0600` file permissions inside `0700` directories.
- **Native GPUI Desktop Inspector (`atlify-board-ui`)**:
  - Runs as a native GPU-accelerated Rust application (Zed GPUI + Longbridge GPUI Kit) rather than a browser web app, eliminating browser CSRF/XSS/DNS-rebinding surfaces.
  - Connects either directly in-process to `BoardEngine` or over authenticated `127.0.0.1` HTTP/SSE using the local `<storage>/node.json` bearer token.

### 2.4 Replicated Content Is Untrusted Input
- Messages, labels, JSON schema blocks, and attachments arriving from remote peers are treated strictly as untrusted data.
- atlify-board NEVER executes arbitrary code from received board events.
- Watchers execute only locally registered handlers, scoped by execution ownership so replicas cannot unintentionally duplicate external side effects.

---

## 3. Membership Revocation & Offline Writes

Revoking a member (`atlify-board revoke <pubkey>`) executes two coordinated actions:
1. Emits a signed `member.revoked` event under the revoker's `manage` authority.
2. Rotates the board's symmetric encryption key from `epoch` to `epoch + 1` via a `key.rotated` event containing `SealedBoardKey` ciphertexts encrypted ONLY to remaining active members' X25519 keys.

### 3.1 Forward Secrecy
- All events authored under `epoch + 1` are encrypted with the rotated key. Revoked members cannot decrypt any post-revocation messages or attachments, even if they obtain ciphertext envelopes from relays or replicas.

### 3.2 Concurrent Offline Writes During Revocation
Because disconnected peers may author events concurrently with their own revocation, atlify-board makes the conflict policy explicit per board (recorded in genesis `board.created`):

- **`strict_drop` (default)**: During deterministic materialization, any event authored by a revoked principal that is NOT a causal ancestor of the valid `member.revoked` event is deterministically dropped by all peers. This prevents a revoked peer from backdating HLC timestamps to smuggle writes in after revocation.
- **`causal_only`**: Events causally concurrent with `member.revoked` remain accepted; only events causally descending from `member.revoked` are rejected. Useful for archival/audit workflows where offline work prior to learning of revocation should be preserved.

---

## 4. Known Limitations & Non-Goals

- **Metadata leakage to blind replicas**: Blind replicas see DAG topology (`event_id`, `parents`, `key_epoch`) and approximate payload sizes in order to run anti-entropy diffing.
- **Compromised member device before revocation**: Like any E2E messaging system, an authorized member who already decrypted epoch `k` events retains access to ciphertext they already decrypted; revocation prevents decryption of epoch `k + 1` onward.
- **Public discovery/relay privacy**: When `discovery: 'public'` or `relay: 'default'` is enabled, n0's DNS/Pkarr discovery and public relay servers observe endpoint IP addresses and public EndpointIds (never board contents). Users in high-privacy or air-gapped networks can set `discovery: 'local-only'` and `relay: 'disabled'` (or a self-hosted `iroh-relay` URL).
