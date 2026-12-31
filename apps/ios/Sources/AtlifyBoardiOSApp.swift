import SwiftUI

@main
struct AtlifyBoardiOSApp: App {
    @StateObject private var store = AtlifyBoardStore()

    var body: some Scene {
        WindowGroup {
            Group {
                if store.isBooting {
                    ProgressView("Starting atlify-board P2P node...")
                        .task { await store.boot() }
                } else if store.activeBoardId == nil {
                    OnboardingView()
                } else {
                    WorkspaceTabView()
                }
            }
            .environmentObject(store)
            .alert("atlify-board", isPresented: Binding(
                get: { store.errorMessage != nil },
                set: { if !$0 { store.errorMessage = nil } }
            )) {
                Button("OK", role: .cancel) { store.errorMessage = nil }
            } message: {
                Text(store.errorMessage ?? "")
            }
        }
    }
}
