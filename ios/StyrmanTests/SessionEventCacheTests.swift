import Foundation
import Testing
@testable import Styrman

struct SessionEventCacheTests {
    private let one = SessionEventCache.Key(machine: "Mac A", session: "session")
    private let two = SessionEventCache.Key(machine: "Mac B", session: "session")

    private func event(_ seq: UInt64) -> String {
        let kind = seq == 2
            ? #"{"type":"permission_requested","request":"r","tool":{"name":"Bash","kind":"execute","title":"Run ls","input":{}},"options":[]}"#
            : #"{"type":"future_event"}"#
        return #"{"session":"session","seq":\#(seq),"kind":\#(kind)}"#
    }

    private func frame(_ seq: UInt64) -> Data {
        Data(#"{"type":"events","session":"session","events":[{"session":"session","seq":\#(seq),"kind":{"type":"future_event"}}]}"#.utf8)
    }

    private func root() -> URL {
        FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
    }

    @Test func cachedWindowResumesLiveAndFillsTheGapOnReopen() async {
        let root = root()
        defer { try? FileManager.default.removeItem(at: root) }
        let cache = SessionEventCache(root: root)
        let window = Data(#"{"type":"history_window","session":"session","window_from_seq":4,"last_seq":5,"complete":true,"events":[\#(event(2)),\#(event(4)),\#(event(5))]}"#.utf8)
        await cache.storeWindow([window], to: one, head: 5)
        await cache.append(frame(6), to: one, after: 5, through: 6)
        await cache.flushAll()

        let reopened = SessionEventCache(root: root)
        let partial = await reopened.load(one)
        #expect(partial.before == 4 && partial.head == 6)
        #expect(partial.events.map(\.seq) == [2, 4, 5, 6])
        let earlier = Data(#"{"type":"history_page","session":"session","before_seq":4,"next_before_seq":1,"events":[\#(event(1)),\#(event(2)),\#(event(3))]}"#.utf8)
        await reopened.appendHistoryPage(earlier, to: one, head: 6)
        await reopened.append(frame(7), to: one, after: 6, through: 7)
        await reopened.flushAll()
        let complete = await SessionEventCache(root: root).load(one)
        #expect(complete.before == nil && complete.head == 7)
        #expect(complete.events.map(\.seq) == [1, 2, 3, 4, 5, 6, 7])
    }

    @Test func roundTripAndForgetOnlyOneMachine() async {
        let root = root()
        defer { try? FileManager.default.removeItem(at: root) }
        let cache = SessionEventCache(root: root)
        await cache.append(frame(1), to: one, after: 0, through: 1)
        await cache.append(frame(2), to: one, after: 1, through: 2)
        await cache.append(frame(1), to: two, after: 0, through: 1)
        await cache.flushAll()

        let reopened = SessionEventCache(root: root)
        #expect(await reopened.load(one).events.map(\.seq) == [1, 2])
        #expect(await reopened.load(two).events.map(\.seq) == [1])
        await reopened.append(frame(3), to: one, after: 2, through: 3)
        #expect(await reopened.load(one).events.map(\.seq) == [1, 2, 3])
        await reopened.forget(machine: one.machine)
        #expect(await reopened.load(one).events.isEmpty)
        #expect(await reopened.load(two).events.map(\.seq) == [1])
    }

    @Test func evictsOldestAndRejectsAnAppendWithoutItsPrefix() async {
        let root = root()
        defer { try? FileManager.default.removeItem(at: root) }
        let bytes = frame(1).count + 4
        let cache = SessionEventCache(root: root, totalLimit: bytes, sessionLimit: bytes * 2)
        await cache.append(frame(1), to: one, after: 0, through: 1)
        await cache.flushAll()
        // Make the first entry unambiguously older, including on coarse filesystems.
        let files = FileManager.default.enumerator(at: root, includingPropertiesForKeys: nil)
        for case let file as URL in files?.allObjects ?? [] where file.pathExtension == "events" {
            try? FileManager.default.setAttributes([.modificationDate: Date.distantPast], ofItemAtPath: file.path)
        }
        await cache.append(frame(1), to: two, after: 0, through: 1)
        await cache.flushAll()
        #expect(await cache.load(one).events.isEmpty)
        #expect(await cache.load(two).events.map(\.seq) == [1])
        await cache.append(frame(2), to: one, after: 1, through: 2)
        #expect(await cache.load(one).events.isEmpty)
    }

    @Test func dropsOversizedAndIncompleteSessions() async {
        let root = root()
        defer { try? FileManager.default.removeItem(at: root) }
        let cache = SessionEventCache(root: root, sessionLimit: frame(1).count + 4)
        await cache.append(frame(1), to: one, after: 0, through: 1)
        await cache.flushAll()
        await cache.append(frame(2), to: one, after: 1, through: 2)
        #expect(await cache.load(one).events.isEmpty)

        await cache.append(frame(2), to: two, after: 0, through: 2)
        #expect(await cache.load(two).events.isEmpty)
    }

    @MainActor
    @Test func resetClearsCachedCursorAndKeepsLocalPrompts() async {
        let root = root()
        defer { try? FileManager.default.removeItem(at: root) }
        let cache = SessionEventCache(root: root)
        await cache.append(frame(1), to: one, after: 0, through: 1)
        await cache.append(frame(2), to: one, after: 1, through: 2)
        let timeline = SessionTimeline(sessionId: one.session)
        timeline.restoreHistory(await cache.load(one).events)
        let prompt = timeline.addPending("still waiting", outbox: true)
        #expect(timeline.lastSeq == 2 && timeline.loaded && !timeline.isLive)
        #expect(!SessionEventCache.needsReset(requested: timeline.lastSeq, reported: 2))
        #expect(!SessionEventCache.needsReset(requested: timeline.lastSeq, reported: 3))
        if SessionEventCache.needsReset(requested: timeline.lastSeq, reported: 1) {
            timeline.resetHistory()
            await cache.remove(one)
        }
        #expect(timeline.lastSeq == 0 && !timeline.loaded && !timeline.isLive)
        #expect(timeline.pending.map(\.id) == [prompt])
        #expect(await cache.load(one).events.isEmpty)
    }
}
