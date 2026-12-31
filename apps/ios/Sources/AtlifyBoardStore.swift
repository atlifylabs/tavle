import Foundation
import SwiftUI
import AtlifyBoardMobileFFI

@MainActor
final class AtlifyBoardStore: ObservableObject {
    @Published var isBooting = true
    @Published var isSyncing = false
    @Published var identity: MobileIdentity?
    @Published var boards: [MobileBoardSummary] = []
    @Published var activeBoardId: String?
    @Published var snapshot: MobileBoardSnapshot?
    @Published var dmSnapshot: MobileBoardSnapshot?
    @Published var errorMessage: String?
    @Published var statusBanner: String?

    private var node: AtlifyBoardMobileNode?
    private var eventLoopTask: Task<Void, Never>?

    private var storageDirectory: URL {
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        let dir = base.appendingPathComponent("atlify-board", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    func boot(handle: String? = nil) async {
        isBooting = true
        errorMessage = nil
        do {
            let opened = try await AtlifyBoardMobileNode.open(
                storageDir: storageDirectory.path,
                handle: handle,
                enableNetwork: true
            )
            self.node = opened
            self.identity = try await opened.whoami()
            let existingBoards = try await opened.listBoards()
            self.boards = existingBoards
            if let first = existingBoards.first {
                await selectBoard(first.boardId)
            }
        } catch {
            self.errorMessage = "Failed to start atlify-board node: \(error)"
        }
        isBooting = false
    }

    func selectBoard(_ boardId: String) async {
        activeBoardId = boardId
        await refreshSnapshot()
        startEventLoop(for: boardId)
    }

    func refreshSnapshot() async {
        guard let node, let boardId = activeBoardId else { return }
        do {
            let snap = try await node.snapshot(boardId: boardId)
            self.snapshot = snap
            self.boards = snap.boards
            self.identity = snap.me
        } catch {
            self.errorMessage = "Refresh failed: \(error)"
        }
    }

    func syncNow() async {
        guard let node, let boardId = activeBoardId else { return }
        isSyncing = true
        defer { isSyncing = false }
        do {
            let outcome = try await node.syncBoard(boardId: boardId)
            await refreshSnapshot()
            if outcome.eventsPulled > 0 || outcome.eventsPushed > 0 {
                statusBanner = "Synced \(outcome.peersSynced) peer(s) · ↓\(outcome.eventsPulled) ↑\(outcome.eventsPushed)"
            } else {
                statusBanner = "Up to date (\(outcome.peersSynced) peer(s))"
            }
        } catch {
            self.errorMessage = "Sync failed: \(error)"
        }
    }

    func joinInvite(ticket: String, preferredHandle: String?) async -> Bool {
        let trimmedTicket = ticket.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedTicket.isEmpty else {
            errorMessage = "Paste an ab1_... invite ticket first."
            return false
        }
        if node == nil {
            await boot(handle: preferredHandle)
        }
        guard let node else { return false }
        isSyncing = true
        defer { isSyncing = false }
        do {
            let board = try await node.joinInvite(ticket: trimmedTicket)
            await selectBoard(board.boardId)
            statusBanner = "Joined #\(board.name)"
            return true
        } catch {
            errorMessage = "Join failed: \(error)"
            return false
        }
    }

    func createBoard(name: String, isPrivate: Bool = true, preferredHandle: String?) async -> Bool {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return false }
        if node == nil {
            await boot(handle: preferredHandle)
        }
        guard let node else { return false }
        do {
            let board = try await node.createBoard(name: trimmed, isPrivate: isPrivate)
            await selectBoard(board.boardId)
            return true
        } catch {
            errorMessage = "Create board failed: \(error)"
            return false
        }
    }

    func createInvite() async -> String? {
        guard let node, let boardId = activeBoardId else { return nil }
        do {
            return try await node.createInvite(boardId: boardId, expiresInS: 86_400)
        } catch {
            errorMessage = "Invite failed: \(error)"
            return nil
        }
    }

    func postMessage(channel: String, text: String) async {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let node, let boardId = activeBoardId, !trimmed.isEmpty else { return }
        do {
            _ = try await node.postMessage(boardId: boardId, channel: channel, text: trimmed)
            await refreshSnapshot()
        } catch {
            errorMessage = "Send failed: \(error)"
        }
    }

    func loadThread(rootMsgId: String) async -> MobileThreadDetail? {
        guard let node, let boardId = activeBoardId else { return nil }
        do {
            return try await node.getThread(boardId: boardId, rootMsgId: rootMsgId)
        } catch {
            errorMessage = "Load thread failed: \(error)"
            return nil
        }
    }

    func reply(rootMsgId: String, text: String) async {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let node, let boardId = activeBoardId, !trimmed.isEmpty else { return }
        do {
            _ = try await node.replyMessage(boardId: boardId, rootMsgId: rootMsgId, text: trimmed)
            await refreshSnapshot()
        } catch {
            errorMessage = "Reply failed: \(error)"
        }
    }

    func toggleReaction(msgId: String, emoji: String) async {
        guard let node, let boardId = activeBoardId else { return }
        do {
            _ = try await node.toggleReaction(boardId: boardId, msgId: msgId, emoji: emoji)
            await refreshSnapshot()
        } catch {
            errorMessage = "Reaction failed: \(error)"
        }
    }

    func createTask(channel: String, text: String, assignedFor: String? = nil) async {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let node, let boardId = activeBoardId, !trimmed.isEmpty else { return }
        do {
            _ = try await node.createTask(
                boardId: boardId,
                channel: channel,
                text: trimmed,
                assignedFor: assignedFor
            )
            await refreshSnapshot()
        } catch {
            errorMessage = "Create task failed: \(error)"
        }
    }

    func toggleTaskCompletion(_ task: MobileMessage) async {
        guard let node, let boardId = activeBoardId else { return }
        let state = task.task?.state ?? "ready"
        do {
            if state == "completed" || state == "canceled" || state == "failed" {
                _ = try await node.reopenTask(boardId: boardId, taskId: task.msgId)
            } else {
                _ = try await node.completeTask(boardId: boardId, taskId: task.msgId, result: nil)
            }
            await refreshSnapshot()
        } catch {
            errorMessage = "Task update failed: \(error)"
        }
    }

    func claimTask(_ taskId: String) async {
        guard let node, let boardId = activeBoardId else { return }
        do {
            _ = try await node.claimTask(boardId: boardId, taskId: taskId, leaseS: 600)
            await refreshSnapshot()
        } catch {
            errorMessage = "Claim failed: \(error)"
        }
    }

    func openPeerDm(pubkey: String, handle: String?) async -> String? {
        guard let node else { return nil }
        do {
            let board = try await node.openPeerDm(peerPubkey: pubkey, handle: handle)
            await refreshSnapshot()
            return board.boardId
        } catch {
            errorMessage = "Open DM failed: \(error)"
            return nil
        }
    }

    func loadDmSnapshot(_ dmBoardId: String) async {
        guard let node else { return }
        do {
            dmSnapshot = try await node.snapshot(boardId: dmBoardId)
        } catch {
            errorMessage = "Load DM failed: \(error)"
        }
    }

    func sendDm(_ dmBoardId: String, text: String) async {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let node, !trimmed.isEmpty else { return }
        do {
            _ = try await node.sendDm(dmBoardId: dmBoardId, text: trimmed)
            await loadDmSnapshot(dmBoardId)
            await refreshSnapshot()
        } catch {
            errorMessage = "Send DM failed: \(error)"
        }
    }

    func markInboxRead(_ threadId: String) async {
        guard let node, let boardId = activeBoardId else { return }
        do {
            try await node.markInbox(boardId: boardId, threadId: threadId, read: true)
            await refreshSnapshot()
        } catch {
            errorMessage = "Mark read failed: \(error)"
        }
    }

    private func startEventLoop(for boardId: String) {
        eventLoopTask?.cancel()
        eventLoopTask = Task { [weak self] in
            guard let self else { return }
            var cursor = self.snapshot?.maxLocalSeq ?? 0
            while !Task.isCancelled {
                guard let node = self.node else { break }
                do {
                    if let ev = try await node.waitNextEvent(
                        boardId: boardId,
                        afterSeq: cursor,
                        timeoutMs: 20_000
                    ) {
                        cursor = max(cursor, ev.localSeq)
                        await self.refreshSnapshot()
                    }
                } catch {
                    try? await Task.sleep(nanoseconds: 2_000_000_000)
                }
            }
        }
    }
}
