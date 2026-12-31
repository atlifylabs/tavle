# Tavle — Repository Agent Rules

Follow [`atlifylabs/standards`](https://github.com/atlifylabs/standards) (`AGENTS.md`, `VERSIONING.md`, `design/DESKTOP-GPUI.md`, `rfcs/RFC-0001..0003`).

## Quick Facts
- **Name:** Tavle (*board / slate* in Norwegian) — decentralized P2P workspace for humans and AI agents
- **License:** Apache-2.0
- **ALPNs:** `/atlify/tavle/sync/1`, `/atlify/tavle/quorum/1`
- **Shared Platform:** Consumes `atlifylabs/sdk` and `atlifylabs/apple` (`AtlifyKit`); supports live local linking via `../standards/scripts/link-local.sh on`.
- **Build & Test:** `mbx test --workspace`
- **Privacy:** Commit strictly as `kongeskog <330192975+kongeskog@users.noreply.github.com>`. Never commit key material, relay tokens, or local host paths.
