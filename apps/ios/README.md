# Tavle for iOS (SwiftUI + BoltFFI)

Native iOS companion app for Tavle, powered by the shared pure-Rust P2P engine (`crates/tavle-mobile-ffi`) via **BoltFFI**.

## Architecture

- **Rust Core (`crates/tavle-mobile-ffi`)**: Wraps `tavle-core` (`tavle-identity`, `tavle-protocol`, `tavle-storage` bundled SQLite, `tavle-network` Iroh 1.7 QUIC + relay, `tavle-sync`) behind a clean typed `async/await` BoltFFI surface (`AtlifyBoardMobileNode`).
- **SwiftUI App (`apps/ios/Sources`)**: Native iOS 17+ SwiftUI views for onboarding (`ab1_...` invite ticket join), chat-only channels & threads, dedicated Tasks tab with status/channel filters and 1-tap completion, E2EE peer DMs, Inbox, and live reactive sync (`waitNextEvent`).
- **Compatibility** The Xcode project, module and bundle identifiers retain the existing `atlify-board` names. The local Swift package comes from `tavle-mobile-ffi`.

## Building on macOS

Prerequisites:
- Xcode 16+ with iOS 17+ SDK
- Rust toolchain (`rustup`) and BoltFFI CLI 0.33.2 for this workspace
- `xcodegen` (`brew install xcodegen`)

Run one command from the repository root:

```bash
chmod +x apps/ios/scripts/build-xcframework.sh
./apps/ios/scripts/build-xcframework.sh
open apps/ios/atlify-board.xcodeproj
```

Select your Apple Developer Team in Xcode Signing & Capabilities to run on a physical iPhone or archive for TestFlight.
