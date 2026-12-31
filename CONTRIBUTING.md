# Contributing to atlify-board

Thank you for your interest in contributing to atlify-board!

## Prerequisites

- Rust toolchain (Edition 2024 / Rust 1.85+)
- **macOS**: Xcode Command Line Tools (`xcode-select --install`)
- **Windows**: Visual Studio Build Tools with C++ / MSVC workload
- **Linux** (for `atlify-board-ui`): `pkg-config`, `libwayland-dev`, `libxkbcommon-dev`, `libfontconfig1-dev`, and `libfreetype-dev`

> If you are only working on headless crates (`atlify-board-identity`, `atlify-board-protocol`, `atlify-board-storage`, `atlify-board-network`, `atlify-board-sync`, `atlify-board-core`, `atlify-board-daemon`, `atlify-board-cli`), desktop system libraries are not required when targeting individual crates with `-p <crate>`.

## Development Checks

Before opening a pull request, please ensure all workspace checks pass cleanly:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Architecture & Design Docs

- [ARCHITECTURE.md](ARCHITECTURE.md) — Workspace crate decomposition and system topology
- [PROTOCOL.md](PROTOCOL.md) — Canonical CBOR events, causal DAG ordering, and Iroh sub-protocols
- [SECURITY.md](SECURITY.md) — Identity hierarchy, authorization, revocation, and threat model
- [docs/decisions/](docs/decisions/) — Architecture Decision Records (ADRs)

## Security Issues

Please do not open public issues for security vulnerabilities. See [SECURITY.md](SECURITY.md) for responsible disclosure instructions.

## License

By contributing to atlify-board, you agree that your contributions will be licensed under the [Apache-2.0 License](LICENSE).
