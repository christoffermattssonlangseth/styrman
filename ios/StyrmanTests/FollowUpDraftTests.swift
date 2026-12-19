import Foundation
import Testing
@testable import Styrman

struct FollowUpDraftTests {
    private func event(_ seq: UInt64, _ kind: EventKind, source: String = "hook") -> Event {
        Event(session: "s", seq: seq, atMs: Int64(seq), source: source, kind: kind)
    }

    @MainActor @Test func followsTheFinishedTurnAndUsesTheFinalReplyRow() {
        let timeline = SessionTimeline(sessionId: "s")
        timeline.isLive = true
        timeline.apply([event(1, .turnStarted)])
        let draft = FollowUpDraft(text: "Add coverage", turnStart: 1)
        #expect(timeline.activeFollowUpTurn == draft.turnStart)

        timeline.apply([
            event(2, .assistantMessage(id: "remark", text: "Working", delta: false)),
            event(3, .assistantMessage(id: "answer", text: "First part", delta: true)),
            event(4, .assistantMessage(id: "answer", text: "Final answer", delta: false)),
        ])
        #expect(timeline.followUpCompletion(for: draft, summary: nil) == nil)

        timeline.apply([
            event(5, .turnEnded(reason: "end_turn", lastMessage: "Final answer")),
            event(6, .turnStarted),
            event(7, .assistantMessage(id: "later", text: "Later answer", delta: false)),
            event(8, .turnEnded(reason: "end_turn", lastMessage: "Later answer")),
        ])
        #expect(timeline.followUpCompletion(for: draft, summary: nil) == .init(replyID: "3", outcome: .finished))
    }

    @Test(arguments: [
        ("failed", FollowUpDraft.Outcome.failed),
        ("interrupted", FollowUpDraft.Outcome.interrupted),
        ("max_steps", FollowUpDraft.Outcome.maxSteps),
        ("refusal", FollowUpDraft.Outcome.refused),
    ])
    func keepsTheTurnOutcomeWithoutAReply(reason: String, outcome: FollowUpDraft.Outcome) {
        var turns = FollowUpTurns()
        turns.record(event(1, .turnStarted), replyID: nil)
        let draft = FollowUpDraft(text: "Keep me", turnStart: 1)
        turns.record(event(2, .turnEnded(reason: reason, lastMessage: nil)), replyID: nil)
        #expect(turns.completion(for: draft, caughtUpStatus: nil) == .init(replyID: nil, outcome: outcome))
    }

    @Test func treatsTheDeliveryAndItsHookAsOneTurn() {
        var turns = FollowUpTurns()
        turns.record(event(1, .turnStarted, source: "daemon"), replyID: nil)
        let draft = FollowUpDraft(text: "Hold this", turnStart: 1)
        turns.record(event(2, .userMessage(text: "Work", fromPhone: true), source: "daemon"), replyID: nil)
        turns.record(event(3, .turnStarted), replyID: nil)
        #expect(turns.activeStart == 1)
        #expect(turns.completion(for: draft, caughtUpStatus: .working) == nil)
        #expect(turns.completion(for: draft, caughtUpStatus: .needsApproval) == nil)
        #expect(turns.completion(for: draft, caughtUpStatus: .waiting) == .init(replyID: nil, outcome: .finished))
    }

    @Test func aNewTurnCannotInheritADraftFromAMissingStop() {
        var turns = FollowUpTurns()
        turns.record(event(1, .turnStarted), replyID: nil)
        let draft = FollowUpDraft(text: "Hold this", turnStart: 1)
        turns.record(event(2, .turnStarted), replyID: nil)
        turns.record(event(3, .assistantMessage(id: "later", text: "Later answer", delta: false)), replyID: "3")
        #expect(turns.completion(for: draft, caughtUpStatus: .working) == .init(replyID: nil, outcome: .interrupted))
    }

    @MainActor @Test func waitsForTheTimelineToReachTheWaitingSummary() throws {
        let timeline = SessionTimeline(sessionId: "s")
        timeline.isLive = true
        let json = """
        {"id":"s","agent":"claude","native_id":"native","shared":true,
         "status":"waiting","created_ms":1,"updated_ms":2,"last_seq":2}
        """
        let waiting = try JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
        let draft = FollowUpDraft(text: "Hold this", turnStart: 1)
        timeline.apply([event(1, .turnStarted)])
        #expect(timeline.followUpCompletion(for: draft, summary: waiting) == nil)
        timeline.apply([event(2, .assistantMessage(id: "a", text: "Answer", delta: false))])
        #expect(timeline.followUpCompletion(for: draft, summary: waiting) == .init(replyID: "2", outcome: .finished))
    }

    @MainActor @Test func restoresTheOriginalReplyAcrossThousandsOfLaterEvents() {
        let timeline = SessionTimeline(sessionId: "s")
        let draft = FollowUpDraft(text: "Hold this", turnStart: 1)
        let history = (0..<2_000).flatMap { turn -> [Event] in
            let start = UInt64(turn * 3 + 1)
            return [
                event(start, .turnStarted),
                event(start + 1, .assistantMessage(id: "reply-\(turn)", text: "Answer", delta: false)),
                event(start + 2, .turnEnded(reason: "end_turn", lastMessage: "Answer")),
            ]
        }
        timeline.restoreHistory(history)
        #expect(timeline.followUpCompletion(for: draft, summary: nil) == .init(replyID: "2", outcome: .finished))
    }

    @MainActor @Test func replayCanFinishADraftWhoseStartWasTrimmed() {
        let timeline = SessionTimeline(sessionId: "s")
        let draft = FollowUpDraft(text: "Keep me", turnStart: 2)
        timeline.restoreHistory([event(50, .assistantMessage(id: "tail", text: "Answer", delta: false))])
        #expect(timeline.followUpCompletion(for: draft, summary: nil) == nil)
        timeline.apply([event(51, .turnEnded(reason: "end_turn", lastMessage: "Answer"))])
        #expect(timeline.followUpCompletion(for: draft, summary: nil) == .init(replyID: nil, outcome: .finished))
    }

    @Test func trimmedStartCanUseACaughtUpStatusWithoutAdoptingAnotherReply() {
        var turns = FollowUpTurns()
        let draft = FollowUpDraft(text: "Keep me", turnStart: 1)
        #expect(turns.completion(for: draft, caughtUpStatus: .waiting) == nil)
        turns.record(event(50, .turnStarted), replyID: nil)
        turns.record(event(51, .assistantMessage(id: "later", text: "Later answer", delta: false)), replyID: "51")
        #expect(turns.completion(for: draft, caughtUpStatus: .working) == nil)
        #expect(turns.completion(for: draft, caughtUpStatus: .waiting) == .init(replyID: nil, outcome: .finished))
        #expect(turns.completion(for: draft, caughtUpStatus: .done) == .init(replyID: nil, outcome: .interrupted))
    }

    @MainActor @Test func persistsUntilReopenedAndKeepsSessionsSeparate() throws {
        let suite = "FollowUpDraftTests.\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }

        let first = ComposerDrafts(defaults: defaults)
        let draft = FollowUpDraft(text: "Waiting for the answer", turnStart: 3, attachmentPaths: ["/uploads/photo.jpg"])
        let ready = FollowUpDraft(text: "Second draft", turnStart: 9, ready: .init(replyID: "12", outcome: .interrupted))
        first.saveText("Ordinary draft", for: "a")
        first.stageQuote("Staged quote", for: "a")
        first.saveFollowUp(draft, for: "a")
        first.saveFollowUp(ready, for: "b")

        let reopened = ComposerDrafts(defaults: UserDefaults(suiteName: suite))
        #expect(reopened.followUp(for: "a") == draft)
        #expect(reopened.followUp(for: "b") == ready)
        #expect(FollowUpTurns().completion(for: ready, caughtUpStatus: nil) == ready.ready)
        reopened.saveFollowUp(nil, for: "a")
        #expect(first.followUp(for: "a") == nil)
        #expect(first.followUp(for: "b") == ready)
        #expect(reopened.text(for: "a") == "Ordinary draft")
        #expect(reopened.quote(for: "a") == "Staged quote")
    }

    @Test func composesTheStagedQuoteAndKeepsAnyTextAlreadyInTheComposerOnEdit() {
        let draft = FollowUpDraft(text: "Please add coverage", turnStart: 1)
        #expect(draft.message(quote: "First line\nSecond line") == "> First line\n> Second line\n\nPlease add coverage")
        #expect(draft.message(quote: nil) == draft.text)
        #expect(draft.editing(existingText: "Unrelated thought") == "Unrelated thought\n\nPlease add coverage")
        #expect(draft.editing(existingText: "") == draft.text)
    }

    @Test func decodesOldDraftsAndRoundTripsAttachmentPaths() throws {
        let oldData = Data(#"{"text":"An old draft","turnStart":42,"ready":{"outcome":"finished"}}"#.utf8)
        let old = try JSONDecoder().decode(FollowUpDraft.self, from: oldData)
        #expect(old == FollowUpDraft(text: "An old draft", turnStart: 42, ready: .init(replyID: nil, outcome: .finished)))

        let draft = FollowUpDraft(text: "See these", turnStart: 43,
                                  attachmentPaths: ["/uploads/one.jpg", "/uploads/a b.png"])
        let encoded = try JSONEncoder().encode(draft)
        #expect(try JSONDecoder().decode(FollowUpDraft.self, from: encoded) == draft)
        #expect(draft.message(quote: "Previous reply") ==
                "> Previous reply\n\nSee these\n\nAttached (saved on this Mac):\n- /uploads/one.jpg\n- /uploads/a b.png")

        let filesOnly = FollowUpDraft(text: " ", turnStart: 44, attachmentPaths: ["/uploads/one.jpg"])
        #expect(filesOnly.message(quote: nil) == "Attached (saved on this Mac):\n- /uploads/one.jpg")
        #expect(filesOnly.editing(existingText: "Keep typing") == "Keep typing")
    }

    @MainActor @Test func recalledFilesPersistAndCanBeResentWithoutUploading() throws {
        let suite = "FollowUpDraftTests.\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }

        let drafts = ComposerDrafts(defaults: defaults)
        let editor = UUID()
        let receipt = UUID()
        let first = "/uploads/20261219-120000-one.jpg"
        let second = "/uploads/a b.png"
        drafts.saveText("Keep typing", for: "a")
        let prompt = AttachedFiles.compose("Recalled text", paths: [first])
        #expect(drafts.restoreRecalled(prompt, for: "a", editorID: editor, recallID: receipt))
        let reopened = ComposerDrafts(defaults: defaults)
        #expect(reopened.restoreRecalled(prompt, for: "a", editorID: editor, recallID: receipt))
        #expect(reopened.restoreRecalled(AttachedFiles.compose("", paths: [second]), for: "a", editorID: editor))
        #expect(reopened.text(for: "a") == "Keep typing\nRecalled text")
        #expect(reopened.attachmentPaths(for: "a") == [first, second])
        #expect(reopened.attachmentPaths(for: "b").isEmpty)

        reopened.removeAttachmentPaths([second], for: "a")
        let resent = AttachedFiles.compose(reopened.text(for: "a"), paths: reopened.attachmentPaths(for: "a"))
        #expect(AttachedFiles.split(resent)?.paths == [first])
        #expect(AttachedFiles.split(resent)?.files == ["one.jpg"])
    }
}
