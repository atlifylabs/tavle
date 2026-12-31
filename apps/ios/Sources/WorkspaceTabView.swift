import SwiftUI
import AtlifyBoardMobileFFI

struct WorkspaceTabView: View {
    @EnvironmentObject private var store: AtlifyBoardStore
    @State private var selectedTab = 0
    @State private var taskChannelFilter: String?

    private var openTaskCount: Int {
        Int(store.snapshot?.board.openTaskCount ?? 0)
    }

    private var unreadInboxCount: Int {
        Int(store.snapshot?.board.unreadInboxCount ?? 0)
    }

    var body: some View {
        TabView(selection: $selectedTab) {
            ChannelsListView(onOpenChannelTasks: { channel in
                taskChannelFilter = channel
                selectedTab = 1
            })
            .tabItem { Label("Channels", systemImage: "number") }
            .tag(0)

            TasksListView(channelFilter: $taskChannelFilter)
                .tabItem { Label("Tasks", systemImage: "checklist") }
                .badge(openTaskCount)
                .tag(1)

            DirectMessagesView()
                .tabItem { Label("DMs", systemImage: "lock.fill") }
                .tag(2)

            InboxListView()
                .tabItem { Label("Inbox", systemImage: "tray.fill") }
                .badge(unreadInboxCount)
                .tag(3)

            SettingsView()
                .tabItem { Label("Settings", systemImage: "gearshape") }
                .tag(4)
        }
    }
}

struct ChannelsListView: View {
    @EnvironmentObject private var store: AtlifyBoardStore
    let onOpenChannelTasks: (String) -> Void

    var body: some View {
        NavigationStack {
            List {
                if let snap = store.snapshot {
                    Section("Channels") {
                        ForEach(snap.channels, id: \.path) { ch in
                            NavigationLink {
                                ChannelChatView(
                                    channel: ch.path,
                                    openTaskCount: Int(ch.openTaskCount),
                                    onOpenTasks: { onOpenChannelTasks(ch.path) }
                                )
                            } label: {
                                HStack {
                                    Label(ch.path, systemImage: "number")
                                        .font(.body.weight(.medium))
                                    Spacer()
                                    if ch.openTaskCount > 0 {
                                        Text("\(ch.openTaskCount) tasks")
                                            .font(.caption2)
                                            .foregroundStyle(.secondary)
                                            .padding(.horizontal, 6)
                                            .padding(.vertical, 2)
                                            .background(Color.secondary.opacity(0.14), in: Capsule())
                                    }
                                    if ch.threadCount > 0 {
                                        Text("\(ch.threadCount)")
                                            .font(.caption.monospacedDigit())
                                            .foregroundStyle(.secondary)
                                    }
                                }
                            }
                        }
                    }
                }
            }
            .navigationTitle(store.snapshot?.board.name ?? "atlify-board")
            .refreshable { await store.syncNow() }
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button {
                        Task { await store.syncNow() }
                    } label: {
                        if store.isSyncing {
                            ProgressView()
                        } else {
                            Image(systemName: "arrow.triangle.2.circlepath")
                        }
                    }
                }
            }
        }
    }
}

struct ChannelChatView: View {
    @EnvironmentObject private var store: AtlifyBoardStore
    let channel: String
    let openTaskCount: Int
    let onOpenTasks: () -> Void

    @State private var draft = ""

    private var messages: [MobileMessage] {
        (store.snapshot?.chatThreads ?? []).filter { $0.channel == channel }
    }

    var body: some View {
        VStack(spacing: 0) {
            List {
                if messages.isEmpty {
                    ContentUnavailableView(
                        "No messages in #\(channel)",
                        systemImage: "bubble.left.and.bubble.right",
                        description: Text("Tasks live in the Tasks tab so channel chats stay focused on conversations.")
                    )
                } else {
                    ForEach(messages, id: \.msgId) { msg in
                        NavigationLink {
                            ThreadDetailView(rootMsgId: msg.msgId, title: "#\(channel)")
                        } label: {
                            MessageRowView(message: msg)
                        }
                    }
                }
            }
            .listStyle(.plain)
            .refreshable { await store.syncNow() }

            Divider()
            HStack(spacing: 10) {
                TextField("Message #\(channel)...", text: $draft, axis: .vertical)
                    .lineLimit(1...4)
                    .textFieldStyle(.roundedBorder)
                Button {
                    let text = draft
                    draft = ""
                    Task { await store.postMessage(channel: channel, text: text) }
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
        .navigationTitle("#\(channel)")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            if openTaskCount > 0 {
                ToolbarItem(placement: .topBarTrailing) {
                    Button {
                        onOpenTasks()
                    } label: {
                        Label("\(openTaskCount)", systemImage: "checklist")
                            .font(.caption.weight(.semibold))
                    }
                }
            }
        }
    }
}

struct MessageRowView: View {
    let message: MobileMessage

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text(message.byDisplay)
                    .font(.subheadline.weight(.semibold))
                Spacer()
                Text(String(message.createdAt.prefix(16)).replacingOccurrences(of: "T", with: " "))
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
            Text(message.text)
                .font(.body)
                .fixedSize(horizontal: false, vertical: true)
            HStack(spacing: 8) {
                ForEach(message.reactions, id: \.emoji) { r in
                    Text("\(r.emoji) \(r.count)")
                        .font(.caption2)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .background(
                            r.reactedByMe ? Color.accentColor.opacity(0.2) : Color.secondary.opacity(0.14),
                            in: Capsule()
                        )
                }
                if message.replyCount > 0 {
                    Label("\(message.replyCount) \(message.replyCount == 1 ? "reply" : "replies")", systemImage: "arrowshape.turn.up.left")
                        .font(.caption2)
                        .foregroundStyle(.accent)
                }
            }
        }
        .padding(.vertical, 4)
    }
}

struct ThreadDetailView: View {
    @EnvironmentObject private var store: AtlifyBoardStore
    let rootMsgId: String
    let title: String

    @State private var detail: MobileThreadDetail?
    @State private var replyDraft = ""

    var body: some View {
        VStack(spacing: 0) {
            List {
                if let detail {
                    Section("Thread") {
                        MessageRowView(message: detail.root)
                    }
                    Section("Replies (\(detail.replies.count))") {
                        ForEach(detail.replies, id: \.msgId) { reply in
                            MessageRowView(message: reply)
                        }
                    }
                } else {
                    ProgressView("Loading thread...")
                }
            }
            .refreshable { detail = await store.loadThread(rootMsgId: rootMsgId) }

            Divider()
            HStack(spacing: 10) {
                TextField("Reply in thread...", text: $replyDraft, axis: .vertical)
                    .lineLimit(1...4)
                    .textFieldStyle(.roundedBorder)
                Button {
                    let text = replyDraft
                    replyDraft = ""
                    Task {
                        await store.reply(rootMsgId: rootMsgId, text: text)
                        detail = await store.loadThread(rootMsgId: rootMsgId)
                    }
                } label: {
                    Image(systemName: "arrow.up.circle.fill")
                        .font(.title2)
                }
                .disabled(replyDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .background(.bar)
        }
        .navigationTitle(title)
        .navigationBarTitleDisplayMode(.inline)
        .task { detail = await store.loadThread(rootMsgId: rootMsgId) }
    }
}
