# Tavle — Repository Agent Rules

Follow [`atlifylabs/standards`](https://github.com/atlifylabs/standards) (`AGENTS.md`, `VERSIONING.md`, `design/DESKTOP-GPUI.md`, `rfcs/RFC-0001..0003`).

## Quick Facts
- **Name:** Tavle (*board / slate* in Norwegian) — decentralized P2P workspace for humans and AI agents
- **License:** Apache-2.0
- **ALPNs:** `/atlify/tavle/sync/1`, `/atlify/tavle/quorum/1`
- **Shared Platform:** Tavle uses the shared `atlify-gpui` theme and fonts. It owns its board engine and iOS client. Preserve `ab1_` invite compatibility. Check the manifests before attempting SDK overrides.
- **Build & Test:** `mbx test --workspace`
- **Privacy:** Commit strictly as `kongeskog <330192975+kongeskog@users.noreply.github.com>`. Never commit key material, relay tokens, or local host paths.
