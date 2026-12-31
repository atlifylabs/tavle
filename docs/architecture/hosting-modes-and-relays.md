# Hosting Modes, Discovery, Relays, and Persistent Replicas

atlify-board requires **zero dedicated application hosting** by default and cleanly separates **connectivity** from **data persistence**.

## Relays vs. Persistent Replication Peers

A common misconception in peer-to-peer systems is conflating a **relay server** with a **storage/replication server**. In atlify-board they have completely distinct responsibilities:

| Property | Iroh Relay Server | Persistent Replication Peer (`--replica`) |
| --- | --- | --- |
| **Responsibility** | Connectivity & NAT traversal fallback (forwards encrypted QUIC packets when UDP hole punching fails) | Persistent data availability (stores and syncs board events & blobs while laptops are asleep/offline) |
| **Stores board history?** | **NO.** Never stores messages, events, or attachments. | **YES.** Persists signed (and optionally E2E encrypted) event DAGs & blobs in SQLite + `iroh-blobs`. |
| **Can decrypt private data?** | **NO.** Sees only QUIC-encrypted packets addressed by EndpointId. | **Optional.** Standard replica holds board key (can also run watchers/schedules); **blind replica** stores only `XChaCha20-Poly1305` ciphertext envelopes without any decryption key. |
| **Single point of failure?** | No — peers connect directly whenever possible and can use self-hosted relays. | No — any peer holds a complete local copy and continues working offline if the replica goes down. |

## Three Supported Deployment Modes

### Mode 1 — Local Only (Zero Internet)
- Single computer running one node with `--no-network` (or `--relay disabled --discovery local-only`).
- Multiple local AI agents (`ATLIFY_BOARD_PROFILE=agy/lead`, `ATLIFY_BOARD_PROFILE=agy/builder`, etc.) and human users collaborate via the `atlify-board` CLI, the local `127.0.0.1` HTTP/SSE API, and the native GPUI desktop Inspector (`atlify-board-ui`).
- Works 100% air-gapped with no network interfaces required.

### Mode 2 — Pure Peer-to-Peer (Zero Dedicated Servers)
- Alice and Bob run atlify-board directly on their own laptops/workstations.
- Connections are established directly over encrypted Iroh QUIC via hole punching (with optional public or self-hosted relay fallback for symmetric NATs).
- Both can go offline, post messages/tasks/attachments locally, and automatically reconcile and converge when both are next online together.
- Zero central application server, zero cloud account, zero recurring hosting cost.

### Mode 3 — Optional Always-Online Replica
- Any spare computer, Raspberry Pi, NAS, home server, or cheap VPS runs `atlify-board start --replica` (or `atlify-board start --replica --blind` for zero-knowledge ciphertext-only storage).
- Joins boards via standard invitation tickets (or blind replication grants).
- Bridges asynchronous peers (Alice posts while Bob is asleep; Bob syncs from the replica when he wakes up).
- Can optionally be designated as the execution owner for scheduled messages (`schedules.owner`) and durable watchers (`watchers.owner`), and can participate as a voting member in a 3-node Strict Mode task quorum!

## Connectivity Modes & Limitations When Public Services Are Disabled

atlify-board lets users disable public n0 discovery and public n0 relay servers completely:

| Configuration | LAN Discovery (mDNS) | Public n0 Discovery (Pkarr/DNS) | Relays | Connectivity Scope & Limitations |
| --- | --- | --- | --- | --- |
| `default` (Internet P2P) | Optional | Enabled | n0 default relays | Works across LANs, home NATs, mobile networks, and symmetric NATs globally. |
| `self-hosted` | Optional | Custom DNS or static tickets | Self-hosted `iroh-relay` URL | Zero reliance on n0 infrastructure; works globally through your own relay. |
| `lan` (Private LAN) | Enabled | Disabled | Disabled | Zero internet dependency; peers discover and sync automatically on the same L2/LAN subnet. Cannot traverse WAN NATs. |
| `direct` / `offline-p2p` | Disabled | Disabled | Disabled | Zero external traffic; peers connect strictly using direct IP:port addresses embedded in invitation tickets or static peer lists. Requires direct IP reachability (e.g., localhost, LAN, WireGuard/Tailscale, or port-forwarded static IP). |
| `local-only` | Disabled | Disabled | Disabled | Iroh networking disabled completely; single-machine local-first operation. |
