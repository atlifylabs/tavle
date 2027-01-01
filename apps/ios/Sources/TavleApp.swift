import SwiftUI

@main
struct TavleApp: App {
    @StateObject private var store = TavleStore()

    var body: some Scene {
        WindowGroup {
            Group {
                if store.isBooting {
                    ProgressView("Starting Tavle P2P node...")
                        .task { await store.boot() }
                } else if store.activeBoardId == nil {
                    OnboardingView()
                } else {
                    WorkspaceTabView()
                }
            }
            .environmentObject(store)
            .alert("Tavle", isPresented: Binding(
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
