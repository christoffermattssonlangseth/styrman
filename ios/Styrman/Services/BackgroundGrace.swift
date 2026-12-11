import Foundation

/// Keeps the connection alive through a short trip to another app. On `.background`
/// the disconnect is postponed for `grace` seconds (under a background task, so iOS
/// lets the socket and heartbeat run); coming back before that cancels it, so
/// nothing reconnects and nothing flickers. When the grace ends (or iOS is about to
/// suspend the app) the connection is let go cleanly, as before.
@MainActor
final class BackgroundGrace {
    /// Seconds to hold on; iOS usually allows about 30 for a background task.
    static let defaultGrace: TimeInterval = 25

    private let grace: TimeInterval
    private let now: () -> Date
    private let sleep: (TimeInterval) async throws -> Void
    private let beginTask: (@escaping @MainActor () -> Void) -> Int
    private let endTask: (Int) -> Void
    private let disconnect: () -> Void
    private let reconnect: () -> Void

    private(set) var leftAt: Date?
    private(set) var released = false
    private var timer: Task<Void, Never>?
    private var taskId: Int?

    init(grace: TimeInterval = BackgroundGrace.defaultGrace,
         now: @escaping () -> Date = Date.init,
         sleep: @escaping (TimeInterval) async throws -> Void = { try await Task.sleep(for: .seconds($0)) },
         beginTask: @escaping (@escaping @MainActor () -> Void) -> Int,
         endTask: @escaping (Int) -> Void,
         disconnect: @escaping () -> Void,
         reconnect: @escaping () -> Void) {
        self.grace = grace
        self.now = now
        self.sleep = sleep
        self.beginTask = beginTask
        self.endTask = endTask
        self.disconnect = disconnect
        self.reconnect = reconnect
    }

    /// A grace period is running (the connection is still held).
    var holding: Bool { leftAt != nil && !released }

    func enteredBackground() {
        guard leftAt == nil else { return }
        leftAt = now()
        released = false
        taskId = beginTask { [weak self] in self?.release() } // iOS is about to suspend us
        timer = Task { [weak self] in
            guard let self else { return }
            try? await self.sleep(self.grace)
            guard !Task.isCancelled else { return }
            self.release()
        }
    }

    func becameActive() {
        let wasReleased = released
        // The timer can't run while the app is suspended: if it should have fired,
        // the socket is dead anyway; let go properly and connect afresh.
        let overdue = leftAt.map { now().timeIntervalSince($0) >= grace } ?? false
        timer?.cancel()
        timer = nil
        finishTask()
        let wasAway = leftAt != nil
        leftAt = nil
        released = false
        if wasAway, !wasReleased, overdue { disconnect() }
        reconnect() // a no-op when the connection was held
    }

    /// The grace ended or iOS's time is up: disconnect, once.
    func release() {
        guard leftAt != nil, !released else { return }
        released = true
        timer?.cancel()
        timer = nil
        disconnect()
        finishTask()
    }

    private func finishTask() {
        if let id = taskId { endTask(id) }
        taskId = nil
    }
}
