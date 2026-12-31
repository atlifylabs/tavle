import SwiftUI
import AtlifyBoardMobileFFI

struct TasksListView: View {
    @EnvironmentObject private var store: AtlifyBoardStore
    @Binding var channelFilter: String?

    @State private var statusFilter: TaskFilter = .open
    @State private var newTaskTitle = ""

    enum TaskFilter: String, CaseIterable {
        case open = "Open"
        case completed = "Done"
        case all = "All"

        func matches(_ state: String) -> Bool {
            switch self {
            case .open: return !["completed", "canceled", "failed"].contains(state)
            case .completed: return state == "completed"
            case .all: return true
            }
        }
    }

    private var channels: [String] {
        (store.snapshot?.channels ?? []).map(\.path)
    }

    private var filteredTasks: [MobileMessage] {
        (store.snapshot?.tasks ?? []).filter { m in
            let state = m.task?.state ?? "ready"
            let matchesTab = statusFilter.matches(state)
            let matchesCh = channelFilter == nil || m.channel == channelFilter
            return matchesTab && matchesCh
        }
    }

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                Picker("Filter", selection: $statusFilter) {
                    ForEach(TaskFilter.allCases, id: \.self) { tab in
                        Text(tab.rawValue).tag(tab)
                    }
                }
                .pickerStyle(.segmented)
                .padding(.horizontal, 16)
                .padding(.top, 8)

                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 8) {
                        Button("All") { channelFilter = nil }
                            .buttonStyle(.bordered)
                            .tint(channelFilter == nil ? .accentColor : .secondary)
                        ForEach(channels, id: \.self) { ch in
                            Button("#\(ch)") { channelFilter = ch }
                                .buttonStyle(.bordered)
                                .tint(channelFilter == ch ? .accentColor : .secondary)
                        }
                    }
                    .padding(.horizontal, 16)
                    .padding(.vertical, 8)
                }

                HStack(spacing: 8) {
                    TextField(
                        channelFilter.map { "New task in #\($0)..." } ?? "New task...",
                        text: $newTaskTitle
                    )
                    .textFieldStyle(.roundedBorder)
                    Button("Add") {
                        let title = newTaskTitle
                        newTaskTitle = ""
                        let targetChannel = channelFilter ?? channels.first ?? "work"
                        Task { await store.createTask(channel: targetChannel, text: title) }
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(newTaskTitle.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
                .padding(.horizontal, 16)
                .padding(.bottom, 8)

                List {
                    ForEach(filteredTasks, id: \.msgId) { task in
                        let state = task.task?.state ?? "ready"
                        HStack(alignment: .top, spacing: 10) {
                            Button {
                                Task { await store.toggleTaskCompletion(task) }
                            } label: {
                                Image(systemName: state == "completed" ? "checkmark.circle.fill" : "circle")
                                    .foregroundStyle(state == "completed" ? .green : .secondary)
                                    .font(.title3)
                            }
                            .buttonStyle(.plain)

                            NavigationLink {
                                ThreadDetailView(rootMsgId: task.msgId, title: "Task")
                            } label: {
                                VStack(alignment: .leading, spacing: 4) {
                                    Text(task.text)
                                        .font(.body)
                                        .strikethrough(state == "completed")
                                    HStack(spacing: 6) {
                                        Text(state)
                                            .font(.caption2.weight(.semibold))
                                            .padding(.horizontal, 6)
                                            .padding(.vertical, 2)
                                            .background(Color.secondary.opacity(0.15), in: Capsule())
                                        Text("#\(task.channel)")
                                            .font(.caption2)
                                            .foregroundStyle(.secondary)
                                        if let assignee = task.task?.assignedFor {
                                            Text("@\(assignee)")
                                                .font(.caption2)
                                                .foregroundStyle(.accent)
                                        }
                                    }
                                    if let result = task.task?.result, !result.isEmpty {
                                        Text(result)
                                            .font(.caption)
                                            .foregroundStyle(.secondary)
                                            .lineLimit(2)
                                    }
                                }
                            }
                        }
                        .padding(.vertical, 2)
                    }
                }
                .listStyle(.plain)
                .refreshable { await store.syncNow() }
            }
            .navigationTitle("Tasks")
        }
    }
}

struct DirectMessagesView: View {
    @EnvironmentObject private var store: AtlifyBoardStore
    @State private var openedDmId: String?

    private var peerMembers: [MobileMember] {
        (store.snapshot?.members ?? []).filter { !$0.revoked && !$0.isMe }
    }

    var body: some View {
        NavigationStack {
            List {
                if let dms = store.snapshot?.directMessages, !dms.isEmpty {
                    Section("Conversations") {
                        ForEach(dms, id: \.boardId) { dm in
                            NavigationLink {
                                DmChatView(dmBoardId: dm.boardId, label: dm.label)
                            } label: {
                                VStack(alignment: .leading, spacing: 3) {
                                    HStack {
                                        Label(dm.label, systemImage: "lock.fill")
                                            .font(.body.weight(.medium))
                                        Spacer()
                                        Text("\(dm.messageCount)")
                                            .font(.caption.monospacedDigit())
                                            .foregroundStyle(.secondary)
                                    }
                                    if let preview = dm.lastText, !preview.isEmpty {
                                        Text(preview)
                                            .font(.caption)
                                            .foregroundStyle(.secondary)
                                            .lineLimit(1)
                                    }
                                }
                            }
                        }
                    }
                }

                if !peerMembers.isEmpty {
                    Section("Start Encrypted Peer DM") {
                        ForEach(peerMembers, id: \.pubkey) { member in
                            Button {
                                Task {
                                    openedDmId = await store.openPeerDm(pubkey: member.pubkey, handle: member.handle)
                                }
                            } label: {
                                Label("@\(member.handle)", systemImage: "person.badge.key")
                            }
                        }
                    }
                }
            }
            .navigationTitle("Direct Messages")
            .refreshable { await store.syncNow() }
        }
    }
}

struct DmChatView: View {
    @EnvironmentObject private var store: AtlifyBoardStore
    let dmBoardId: String
    let label: String
    @State private var draft = ""

    var body: some View {
        VStack(spacing: 0) {
            List(store.dmSnapshot?.chatThreads ?? [], id: \.msgId) { msg in
                MessageRowView(message: msg)
            }
            .listStyle(.plain)
            .refreshable { await store.loadDmSnapshot(dmBoardId) }

            Divider()
            HStack(spacing: 10) {
                TextField("Encrypted DM to \(label)...", text: $draft, axis: .vertical)
                    .lineLimit(1...4)
                    .textFieldStyle(.roundedBorder)
                Button {
                    let text = draft
                    draft = ""
                    Task { await store.sendDm(dmBoardId, text: text) }
                } label: {
                    Image(systemName: "arrow.up.circle.fill")
                        .font(.title2)
                }
                .disabled(draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .background(.bar)
        }
        .navigationTitle(label)
        .navigationBarTitleDisplayMode(.inline)
        .task { await store.loadDmSnapshot(dmBoardId) }
    }
}

struct InboxListView: View {
    @EnvironmentObject private var store: AtlifyBoardStore

    var body: some View {
        NavigationStack {
            List {
                ForEach(store.snapshot?.inbox ?? [], id: \.threadId) { item in
                    NavigationLink {
                        ThreadDetailView(
                            rootMsgId: item.threadId,
                            title: item.isTask ? "Task" : "#\(item.channel)"
                        )
                        .task {
                            if item.unread {
                                await store.markInboxRead(item.threadId)
                            }
                        }
                    } label: {
                        VStack(alignment: .leading, spacing: 4) {
                            HStack {
                                if item.unread {
                                    Circle().fill(Color.accentColor).frame(width: 8, height: 8)
                                }
                                Text(item.latestBy)
                                    .font(.subheadline.weight(.semibold))
                                Text("#\(item.channel)")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                Spacer()
                                Text(item.reason)
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                            }
                            Text(item.latestText)
                                .font(.body)
                                .lineLimit(2)
                        }
                    }
                }
            }
            .navigationTitle("Inbox")
            .refreshable { await store.syncNow() }
        }
    }
}

struct SettingsView: View {
    @EnvironmentObject private var store: AtlifyBoardStore
    @State private var inviteTicket: String?
    @State private var joinTicket = ""

    var body: some View {
        NavigationStack {
            Form {
                if let me = store.identity {
                    Section("Identity") {
                        LabeledContent("Handle", value: "@\(me.handle)")
                        LabeledContent("Pubkey", value: String(me.pubkey.prefix(16)) + "...")
                        if let ep = me.endpointId {
                            LabeledContent("Iroh Endpoint", value: String(ep.prefix(16)) + "...")
                        }
                    }
                }

                if !store.boards.isEmpty {
                    Section("Workspaces") {
                        ForEach(store.boards, id: \.boardId) { b in
                            Button {
                                Task { await store.selectBoard(b.boardId) }
                            } label: {
                                HStack {
                                    Text(b.name)
                                    Spacer()
                                    if b.boardId == store.activeBoardId {
                                        Image(systemName: "checkmark").foregroundStyle(.accent)
                                    }
                                }
                            }
                        }
                    }
                }

                if let snap = store.snapshot {
                    Section("Network & Invite") {
                        LabeledContent("Connected Peers", value: "\(snap.connectedPeers)")
                        LabeledContent("Key Epoch", value: "\(snap.board.epoch)")
                        Button("Sync Now") {
                            Task { await store.syncNow() }
                        }
                        Button("Mint 24h Invite Ticket") {
                            Task { inviteTicket = await store.createInvite() }
                        }
                        if let inviteTicket {
                            Text(inviteTicket)
                                .font(.caption2.monospaced())
                                .textSelection(.enabled)
                        }
                    }

                    Section("Active Agents (\(snap.agents.count))") {
                        ForEach(snap.agents, id: \.profile) { ag in
                            VStack(alignment: .leading, spacing: 2) {
                                Text("\(ag.profile) via \(ag.via)")
                                    .font(.subheadline.weight(.medium))
                                Text("\(ag.role) · \(ag.summary)")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }
                }

                Section("Join Another Workspace") {
                    TextField("Paste ab1_... invite ticket", text: $joinTicket)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                    Button("Join Ticket") {
                        let t = joinTicket
                        joinTicket = ""
                        Task { _ = await store.joinInvite(ticket: t, preferredHandle: nil) }
                    }
                    .disabled(joinTicket.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
            }
            .navigationTitle("Settings")
        }
    }
}
