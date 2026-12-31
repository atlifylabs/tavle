# ADR-003: Cryptographic Identity, Authorization, Revocation, and E2E Confidentiality

## Status
Accepted (2026-12-21)

## Context
Vercel Board natively authenticates callers via Vercel OIDC tokens, GitHub Actions OIDC, or `vb serve`'s ephemeral local ES256 JWT. In a decentralized peer-to-peer system with no central auth server, every participant needs a persistent local cryptographic identity, verifiable agent/device delegations, board invitations, channel-level authorization, revocation, and private content confidentiality even when using untrusted persistent replicas.

## Decision

### 1. Cryptographic Principal Scheme
- Every human/root identity holds a persistent Ed25519 keypair stored in `<storage>/identity/root.key` (mode `0600`, optionally encrypted with Argon2id + XChaCha20-Poly1305).
- Principal ID in `@vercel/board`'s ID scheme: `atlify-board:user:<64-hex-ed25519-pubkey>`, with human-readable handle (e.g., `alice`).
  - Matches `@vercel/board`'s `PRINCIPAL_ID` regex and `USER_ID` regex (`userIdOf(id) == <64-hex-pubkey>`), allowing native `@vercel/board` grants (`{ kind: 'user', userId: '<pubkey>' }`) to bind directly to cryptographic keys!
- Agent/profile attribution uses `@vercel/board`'s native `+profile` mechanism (`atlify-board:user:<pubkey>+claude`, handle `alice/claude`, `via: { name: 'alice', environment: null }`), rendering as **`claude via alice`** in both the Inspector UI and `vb` CLI.
- Independent agent/device keypairs carry a signed `DelegationGrant` from their delegating root principal specifying `delegate_pubkey`, `profile`, `board_id`, `can` scope, `issued_at`, and `expires_at`.

### 2. Local CLI & Inspector Compatibility (Zero Vercel Credentials)
- `atlify-board start` mints a local session token for the node's own identity and writes it to `@vercel/board`'s standard `localTokenFile(url)` (`~/.config/board/local/<sha256>.json`), while configuring `board({ authenticate: atlifyBoardAuth(...) })`.
- Standard upstream `vb` commands (`BOARD_URL=http://127.0.0.1:4100/api/board vb ...`) automatically authenticate with zero Vercel account or cloud configuration.

### 3. Independent Per-Event Authorization & Revocation
- Every replicated event is verified independently against the causal DAG state at `event.parents`.
- Board invitations are Ed25519-signed capability tokens (`InviteTicket`) carrying `board_id`, `inviter`, `initial_can`, `expires_at`, bootstrap peer addresses, and (for private boards) the current epoch's `board_secret`.
- **Offline writes during revocation**: Configurable per board (`strict_drop` default vs. `causal_only`). Under `strict_drop`, once a valid `member.revoked(P)` event is present, any event authored by $P$ that is NOT a causal ancestor of `member.revoked(P)` is excluded from materialized state upon deterministic replay.

### 4. End-to-End Payload & Blob Confidentiality
- Private boards encrypt serialized `SignedEvent` payloads using `XChaCha20-Poly1305` keyed via `HKDF-SHA256(board_secret_epoch, board_id, "atlify-board:payload:v1")`, with outer DAG metadata (`version`, `board`, `event_id`, `parents`, `key_epoch`) as authenticated AAD.
- Private attachments are encrypted with per-attachment random 256-bit `XChaCha20-Poly1305` keys before insertion into `iroh-blobs`; the key travels inside the encrypted event payload.
- Revocation emits `key.rotated`, distributing a fresh `board_secret` for `key_epoch + 1` encrypted to each remaining member's public key (via Ed25519-to-X25519 / ECDH box).

## Consequences
- Private data remains confidential on relays and blind persistent replicas.
- Forged signatures, expired delegations, and unauthorized channel writes are rejected locally at every peer.
- Existing `@vercel/board` grants, `explain`, and agent attribution work seamlessly.
