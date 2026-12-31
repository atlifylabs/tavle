import SwiftUI
#if canImport(UIKit)
import UIKit
#endif

struct OnboardingView: View {
    @EnvironmentObject private var store: AtlifyBoardStore
    @State private var handle = ""
    @State private var ticket = ""
    @State private var newBoardName = ""
    @State private var isWorking = false

    var body: some View {
        NavigationStack {
            Form {
                Section("Your Handle") {
                    TextField("e.g. ryan-iphone", text: $handle)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                }

                Section {
                    TextField("Paste ab1_... invite ticket", text: $ticket, axis: .vertical)
                        .lineLimit(3...6)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .font(.footnote.monospaced())

                    #if canImport(UIKit)
                    Button("Paste from Clipboard") {
                        if let str = UIPasteboard.general.string {
                            ticket = str.trimmingCharacters(in: .whitespacesAndNewlines)
                        }
                    }
                    #endif

                    Button {
                        Task {
                            isWorking = true
                            _ = await store.joinInvite(ticket: ticket, preferredHandle: handle.isEmpty ? nil : handle)
                            isWorking = false
                        }
                    } label: {
                        HStack {
                            Label("Join Workspace", systemImage: "link.badge.plus")
                            if isWorking { Spacer(); ProgressView() }
                        }
                    }
                    .disabled(ticket.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || isWorking)
                } header: {
                    Text("Join Existing Board")
                } footer: {
                    Text("Encrypted end-to-end over Iroh P2P relays — no central server required.")
                }

                Section("Or Create a New Board") {
                    TextField("Workspace name", text: $newBoardName)
                        .textInputAutocapitalization(.never)
                    Button("Create Private Board") {
                        Task {
                            isWorking = true
                            _ = await store.createBoard(name: newBoardName, isPrivate: true, preferredHandle: handle.isEmpty ? nil : handle)
                            isWorking = false
                        }
                    }
                    .disabled(newBoardName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || isWorking)
                }
            }
            .navigationTitle("atlify-board")
        }
    }
}
