import SwiftUI

@main
struct AtlifyiOSApp: App {
    @StateObject private var store = AtlifyStore()

    var body: some Scene {
        WindowGroup {
            Group {
                if store.isBooting {
                    ProgressView("Starting Atlify P2P node...")
                        .task { await store.boot() }
                } else if store.activeBoardId == nil {
                    OnboardingView()
                } else {
                    WorkspaceTabView()
                }
            }
            .environmentObject(store)
            .alert("Atlify", isPresented: Binding(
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
