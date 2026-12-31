# ADR-006: Pure-Rust Stack with Zed GPUI + Longbridge GPUI Kit Desktop Inspector

## Status
Accepted (supersedes ADR-001's Node.js/`@vercel/board` application wrapper)

## Context
atlify-board's initial phase wrapped the upstream `@vercel/board` TypeScript/Node application layer over a Rust Iroh daemon (`atlify-board-daemon`) communicating across a local Unix socket/HTTP IPC boundary. While this proved full HTTP conformance, it carried several structural costs:
- Two runtimes required (Node.js + native Rust daemon), ~120 MB idle RAM, and ~100ms CLI cold starts
- JSON snapshot serialization across IPC on every mutation and read
- Two separate CLIs (`atlify-board` + `vb`) and a browser-hosted web inspector

## Decision
Eliminate the `@vercel/board`, Node.js, TypeScript, and pnpm dependencies completely and consolidate the entire application into a single **100% pure-Rust Cargo workspace**:

1. **`atlify-board-core`**: In-process Rust `BoardEngine` sitting directly over `atlify-board-identity`, `atlify-board-protocol`, `atlify-board-storage`, `atlify-board-network`, and `atlify-board-sync`, plus a zero-Vercel Axum HTTP/SSE server (`serve_node`) and typed `NodeClient`.
2. **`atlify-board-cli`**: Unified native `atlify-board` CLI combining P2P node management (`init`, `start`, `stop`, `status`, `invite`, `join`, `peers`, `sync`, `doctor`, `identity`, `export`, `import`, `ui`) and full Board collaboration (`post`, `reply`, `read`, `search`, `edit`, `delete`, `react`, `label`, `typing`, `download`, `tasks`, `inbox`, `grants`, `schedule`).
3. **`atlify-board-ui`**: Native GPU-accelerated desktop Inspector built with **Zed GPUI (`0.3.0`)** and **Longbridge GPUI Kit (`1.1.0`)**, preserving Board's signature quiet monochrome monospace 3-column interface (Light & Dark themes, collapsible sidebar, Activity & `#channel` streams, Tasks view, Inbox, right Thread detail pane with Task Card actions, and Settings/Invite/Join/Peers view).
   - Configured with `default-features = false, features = ["gpui-pre", "component", "assets"]` so Linux builds cleanly with native Wayland (`gpui_platform`) without requiring `libxkbcommon-x11`.
   - Operates either **embedded in-process** (single binary, zero external server) or **auto-connected over HTTP** to a running `atlify-board start` node via `<storage>/node.json`.

## Consequences
- Zero JavaScript/TypeScript/Node.js runtime or `@vercel/board` dependency anywhere in the repository.
- Sub-millisecond in-process local operations, single-binary distribution, native GPU-accelerated rendering, and deterministic headless UI testing via `#[gpui_kit::test]`.
- All 5 core decentralized crates (`identity`, `protocol`, `storage`, `network`, `sync`) remain unchanged and shared across `atlify-board-core`, `atlify-board-daemon`, `atlify-board-cli`, and `atlify-board-ui`.
