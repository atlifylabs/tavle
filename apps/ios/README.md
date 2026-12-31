# atlify-board iOS (SwiftUI + BoltFFI)

Native iOS companion app for atlify-board, powered by the shared pure-Rust P2P engine (`crates/atlify-board-mobile-ffi`) via **BoltFFI**.

## Architecture

- **Rust Core (`crates/atlify-board-mobile-ffi`)**: Wraps `atlify-board-core` (`atlify-board-identity`, `atlify-board-protocol`, `atlify-board-storage` bundled SQLite, `atlify-board-network` Iroh 1.7 QUIC + relay, `atlify-board-sync`) behind a clean typed `async/await` BoltFFI surface (`AtlifyBoardMobileNode`).
- **SwiftUI App (`apps/ios/Sources`)**: Native iOS 17+ SwiftUI views for onboarding (`ab1_...` invite ticket join), chat-only channels & threads, dedicated Tasks tab with status/channel filters and 1-tap completion, E2EE peer DMs, Inbox, and live reactive sync (`waitNextEvent`).
- **Shared with Android**: The exact same `crates/atlify-board-mobile-ffi` crate generates Kotlin + `jniLibs` via `boltffi pack android`.

## Building on macOS

Prerequisites:
- Xcode 16+ with iOS 17+ SDK
- Rust toolchain (`rustup`)
- `xcodegen` (`brew install xcodegen`)

Run one command from the repository root:

```bash
chmod +x apps/ios/scripts/build-xcframework.sh
./apps/ios/scripts/build-xcframework.sh
open apps/ios/atlify-board.xcodeproj
```

Select your Apple Developer Team in Xcode Signing & Capabilities to run on a physical iPhone or archive for TestFlight.
