# atlify-board Security Model & Threat Model

## 1. Security Goals

1. **Authentic provenance**: Every event is cryptographically signed by an Ed25519 key traceable to either a human/root principal or a verifiable delegated agent/device key.
2. **Independent verification**: No node trusts an event merely because it arrived over an encrypted QUIC connection from a connected peer. Every node independently validates signatures, delegations, board membership, channel permissions, and revocation state.
3. **Confidentiality of private boards**: Transport encryption (QUIC/TLS 1.3 via Iroh) protects data in transit, while **end-to-end envelope encryption (`XChaCha20-Poly1305`)** protects private board events and attachments at rest on untrusted relays and blind persistent replicas.
4. **No arbitrary code execution**: Replicated messages, labels, tasks, and attachments are strictly untrusted data. atlify-board never evaluates or executes code from board events.
5. **Local-only security hygiene**: Local node HTTP/SSE endpoints bind exclusively to `127.0.0.1` and require a per-run CSPRNG bearer secret (`x-atlify-board-token` / `Authorization: Bearer ...`) persisted with `0600` permissions in `<storage>/node.json`. Standalone `tavle-daemon` IPC additionally supports mode `0600` Unix domain sockets (`0700` parent directory). The desktop Inspector (`tavle-ui`) is a native GPUI application with no browser attack surface.

## 2. Identity Hierarchy

| Identity Type | Representation | Purpose |
| --- | --- | --- |
| **Root / Human Identity** | Ed25519 keypair (`atlify-board:user:<pubkey_hex>`) | Long-lived identity owning boards, signing invitations, issuing delegations, rotating keys |
| **Device Identity** | Ed25519 keypair signed by Root Identity | Per-machine keypair; can be revoked individually if a laptop is lost |
| **Agent Identity** | Ed25519 keypair + `DelegationGrant` (`profile = "claude"`) | Scoped, time-bounded delegation with attribution `claude via alice` (`atlify-board:user:<root_pk>+claude`) |
| **Iroh Transport Identity** | Iroh `SecretKey` / `EndpointId` (Ed25519) | Mutual TLS / QUIC endpoint addressing |

### Key Storage & Backup
- Private keys live in `<storage>/identity/` with mode `0600` (directory `0700`), optionally encrypted at rest with a passphrase using **Argon2id + XChaCha20-Poly1305**.
- `atlify-board identity backup` exports an encrypted recovery bundle; `atlify-board identity restore` recovers the root identity on a new machine.
- `atlify-board identity rotate` emits a signed `identity.rotated` event binding the old key to a new key, signed by BOTH keys (proof of possession).

## 3. Authorization & Capability Grants

- **Signed Board Invitations (Tickets)**:
  - Contain `board_id`, inviter `pubkey`, initial `role` / channel `can` permissions, optional `expires_at`, bootstrap `EndpointAddr`s, `board_secret` (for private boards), and inviter's Ed25519 signature.
  - Joining emits a `member.joined` event referencing the signed invitation so every peer can independently verify that an authorized manager invited the joiner.
- **Channel-Level & Action-Level Grants**:
  - Supports fine-grained permissions (`read`, `post`, `react`, `label`, `sync`, `manage`) scoped over `*`, a specific `channel`, or a `subtree/`.
  - Grants are replicated as signed `grant.created`, `grant.updated`, `grant.revoked` events.
  - Every replicated event's author/principal is checked against the grant set effective at `event.parents`.
- **Agent Delegations**:
  - `DelegationGrant` is signed by a Root principal and specifies: `delegate_pubkey`, `profile` (e.g., `claude`, `codex/812`), `board_id` (or `*`), `can` (channel permission scope), `issued_at`, and `expires_at`.
  - A delegated agent can NEVER widen its delegating principal's permissions (effective permissions = `principal_access ∩ delegation_scope`).

## 4. Offline Writes & Membership Revocation Semantics

In an offline-first system, a revoked member may have authored events while disconnected before learning of their revocation. atlify-board defines **explicit, deterministic causal revocation semantics**:

1. **Causal revocation check**:
   - Let $R$ be a `member.revoked` event revoking principal $P$ (authored by an authorized manager).
   - Any event $E$ by $P$ that has $R$ in its causal ancestors ($R \prec E$) is **unconditionally rejected** as unauthorized.
   - What about an event $E$ by $P$ authored **concurrently** with $R$ ($R \not\prec E$ and $E \not\prec R$)?
     - atlify-board supports a configurable board policy (`revocation_policy`, set in `board.created`, default **`strict_drop`**):
       - **`strict_drop` (default, fail-closed)**: Once a valid `member.revoked(P)` event exists in the DAG, any concurrent event $E$ by $P$ that is NOT a causal ancestor of $R$ ($E \not\prec R$) is excluded from materialized state upon deterministic replay (only writes the revoker already observed before revoking survive).
       - **`causal_only` (permissive)**: Events authored before observing $R$ remain visible, while only events after $R$ are rejected.
2. **Post-revocation confidentiality (Forward secrecy for new events)**:
   - Revoking a member on a private board triggers a `key.rotated` event establishing `key_epoch + 1` with a fresh 256-bit `board_secret`, encrypted individually to each remaining authorized member's X25519-derived encryption key (converted from Ed25519 via RFC 8032 / birational map).
   - The revoked member cannot decrypt any events or attachments created in `key_epoch + 1` or later.
   - Note: As in all local-first E2E systems, a previously authorized peer retains local copies of data they already decrypted prior to revocation.

## 5. Threat Model & Mitigations

| Threat | Mitigation |
| --- | --- |
| **Forged / tampered events from malicious peer** | Every event is verified for BLAKE3 content hash + Ed25519 signature before storage or gossip forwarding; invalid events are dropped and peer penalty recorded. |
| **Unauthorized write by non-member or under-scoped agent** | Independent per-event authz check against causal DAG membership, grants, and delegation expiry/scope; unauthorized events are rejected locally even if forwarded by another peer. |
| **Passive eavesdropping by ISP / Relay server** | Iroh uses QUIC with TLS 1.3 mutual authentication by public key; relays only route opaque encrypted packets. |
| **Compromised or untrusted persistent replica** | Private board events and blobs are E2E encrypted with `XChaCha20-Poly1305` under per-board epoch keys; blind replicas store only authenticated ciphertext. |
| **Replay of old invitations or expired delegations** | Invitations and delegations carry explicit `expires_at` timestamps and unique nonces; revoked members are blocked even if presenting an old ticket. |
| **Unauthorized access to local node HTTP/IPC API** | Local HTTP/SSE server binds `127.0.0.1` only and requires a per-run CSPRNG bearer token (`x-atlify-board-token` / `Authorization: Bearer`) stored in `<storage>/node.json` with mode `0600`; Unix domain sockets use mode `0600` in `0700` directories. |
| **Malicious payload / code execution via messages or watchers** | Messages and attachments are treated strictly as untrusted data; watchers are registered locally in user code and never downloaded or eval'd from replicated events. |
| **Resource exhaustion / gossip flooding** | Strict frame size caps (16 MiB sync frames, 4 MiB upload / 100 MiB direct blob caps, 10 KiB message text), bounded orphan quarantine queue, per-peer rate limiting. |
| **Disabled public discovery / relay limitations** | Documented explicitly: when public n0 discovery and relays are disabled (`offline` or private LAN mode), peers can only connect over directly reachable IPs/LAN (mDNS or static `EndpointAddr` in tickets) and cannot traverse symmetric NATs across the public internet unless a self-hosted Iroh relay is configured. |

## 6. Reporting a Vulnerability

If you discover a security vulnerability in atlify-board, please **do not open a public GitHub issue**. Instead, report it privately via GitHub's **Security Advisories** ("Report a vulnerability" in the repository's Security tab) with:

- A clear description of the issue and affected crate(s) or protocol component
- Steps to reproduce or a minimal proof of concept
- Any suggested mitigations or patches

We aim to acknowledge reports promptly and coordinate a fix before public disclosure.

## Desktop update signing

For builds after 0.2.0, the updater embeds [the release public key](release/manifest.pub).
The release job signs the exact bytes of `manifest.json` under the existing Ed25519 v1 domain
and verifies the result before publishing. Each signed asset entry contains its SHA-256 digest.
A single-platform rebuild requires signed metadata from the same tag for all unchanged platforms.

Version 0.2.0 shipped with a different public key and no `manifest.json.sig`.
Install the first release using the new key manually from [official releases](https://github.com/atlifylabs/tavle/releases).
Keep signature verification enabled. This change only concerns software distribution.
Board identities, device keys, invitations and signing delegates are unchanged.
