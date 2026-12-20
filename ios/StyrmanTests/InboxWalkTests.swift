import Foundation
import Testing
@testable import Styrman

@Suite struct InboxWalkTests {
    // MARK: Commands

    @Test func spokenCommandsMapToWalkCommands() {
        #expect(InboxWalkCommand.parse("Approve.") == .approve)
        #expect(InboxWalkCommand.parse("deny") == .deny)
        #expect(InboxWalkCommand.parse("Next") == .next)
        #expect(InboxWalkCommand.parse("read again") == .repeatCard)
        #expect(InboxWalkCommand.parse("Repeat") == .repeatCard)
        #expect(InboxWalkCommand.parse("Stop walking!") == .stopWalking)
        #expect(InboxWalkCommand.parse("godkänn") == .approve)
        #expect(InboxWalkCommand.parse("nästa") == .next)
    }

    @Test func optionsAreAnsweredByNumber() {
        #expect(InboxWalkCommand.parse("one") == .option(1))
        #expect(InboxWalkCommand.parse("Option two") == .option(2))
        #expect(InboxWalkCommand.parse("number 3") == .option(3))
        #expect(InboxWalkCommand.parse("4") == .option(4))
        #expect(InboxWalkCommand.parse("två") == .option(2))
    }

    @Test func otherTalkIsNotACommand() {
        #expect(InboxWalkCommand.parse("") == nil)
        #expect(InboxWalkCommand.parse("approve the migration and push it") == nil)
        #expect(InboxWalkCommand.parse("stop") == nil)  // plain stop is walk mode's interrupt, not this
        #expect(InboxWalkCommand.parse("one more thing") == nil)
        #expect(InboxWalkCommand.parse("five") == nil)
    }

    // MARK: Cards

    func approval(_ title: String = "swift test", kind: ToolKind = .execute, request: String = "r1",
                  options: [PermissionOption]? = nil) -> PermissionItem {
        PermissionItem(
            request: request,
            tool: ToolInfo(name: "Bash", kind: kind, title: title, input: .object(["command": .string(title)]), locations: nil),
            reason: nil,
            options: options ?? [
                PermissionOption(id: "allow", kind: .allowOnce, label: "Allow"),
                PermissionOption(id: "reject", kind: .rejectOnce, label: "Deny"),
            ])
    }

    func question(_ labels: [String] = ["Now", "Later"], multi: Bool = false, count: Int = 1) -> PermissionItem {
        let q: JSONValue = .object([
            "question": .string("When should it ship?"),
            "multiSelect": .bool(multi),
            "options": .array(labels.map { .object(["label": .string($0)]) }),
        ])
        return PermissionItem(
            request: "q1",
            tool: ToolInfo(name: "AskUserQuestion", kind: .other, title: "Ship",
                           input: .object(["questions": .array(Array(repeating: q, count: count))]), locations: nil),
            reason: nil,
            options: [PermissionOption(id: "answer", kind: .other, label: "Answer")])
    }

    func card(_ p: PermissionItem?, title: String = "swift test", reply: String? = nil, canDecide: Bool = true,
              session: String = "s1", updated: Int64 = 100) -> WalkCard {
        WalkCard.make(sessionId: session, updatedMs: updated, agent: "Claude", repo: "styrman", machine: nil,
                      permission: p, title: title, replyText: reply, canDecide: canDecide)
    }

    @Test func anApprovalIsReadWithWhoWhatAndTheWordsToSay() {
        let c = card(approval())
        #expect(c.spoken() == "Claude in styrman wants to run: swift test. Say approve or deny.")
        #expect(c.outcome(for: .approve) == .send(option: "allow", said: "Approved."))
        #expect(c.outcome(for: .deny) == .send(option: "reject", said: "Denied."))
        let named = WalkCard.make(sessionId: "s", updatedMs: 1, agent: "Codex", repo: "lunta", machine: "Studio Mac",
                                  permission: approval(), title: "ls", replyText: nil, canDecide: true)
        #expect(named.spoken(intro: "2 cards need you.").hasPrefix("2 cards need you. Codex in lunta on Studio Mac wants to run"))
    }

    @Test func aQuestionIsReadWithNumberedOptionsAndAnsweredByNumber() {
        let c = card(question(["Now", "Later", "After the review"]))
        #expect(c.spoken() == "Claude in styrman asks: When should it ship? 1, Now. 2, Later. 3, After the review. Say the number.")
        guard case .send(let option, let said) = c.outcome(for: .option(2)) else { return Issue.record("not sent") }
        #expect(AgentQuestion.answers(in: option) == ["When should it ship?": "Later"])
        #expect(said == "Answered Later.")
        #expect(c.outcome(for: .option(4)) == .say("There is no option 4."))
        // Approve or deny means nothing for a question.
        #expect(c.outcome(for: .approve) == .say("Say the number of an option."))
    }

    @Test func freeTextMultiSelectAndLongQuestionsAreReadAndLeftToTheScreen() {
        let multi = card(question(multi: true))
        #expect(!multi.decidableByVoice)
        #expect(multi.spoken().contains("Look at your phone"))
        #expect(multi.outcome(for: .option(1)) == .say("Look at your phone for this one."))
        let many = card(question(["a", "b", "c", "d", "e"]))
        #expect(!many.decidableByVoice)
        #expect(!card(question(count: 2)).decidableByVoice)
        let reply = card(nil, reply: "Which database do you want?")
        #expect(reply.kind == .reply)
        #expect(reply.spoken().contains("is waiting for you: Which database do you want?"))
        #expect(reply.spoken().contains("Look at your phone"))
        #expect(reply.outcome(for: .approve) == .say("Look at your phone for this one."))
        let terminal = card(PermissionItem(request: "t", tool: ToolInfo(name: "terminal", kind: .other, title: "", input: .null, locations: nil),
                                           reason: nil, options: []))
        #expect(terminal.kind == .terminal)
        #expect(!terminal.decidableByVoice)
    }

    @Test func destructiveOrUndecidableApprovalsCannotBeApprovedByVoice() {
        for cmd in ["rm -rf build", "git push --force origin main", "git reset --hard HEAD~3", "sudo make install",
                    "psql -c 'drop table users'"] {
            let c = card(approval(cmd), title: cmd)
            #expect(!c.decidableByVoice, "\(cmd)")
            #expect(c.outcome(for: .approve) == .say("Look at your phone for this one."))
            #expect(c.spoken().contains("looks destructive"))
        }
        #expect(!card(approval("Delete notes.txt", kind: .delete), title: "Delete notes.txt").decidableByVoice)
        #expect(card(approval("git status"), title: "git status").decidableByVoice)
        // The daemon would not take the answer right now (not live, approver only).
        #expect(!card(approval(), canDecide: false).decidableByVoice)
        // Extra choices beyond allow/deny once belong on the screen.
        let custom = approval(options: [
            PermissionOption(id: "allow", kind: .allowOnce, label: "Allow"),
            PermissionOption(id: "reject", kind: .rejectOnce, label: "Deny"),
            PermissionOption(id: "x", kind: .other, label: "Something else"),
        ])
        #expect(!card(custom).decidableByVoice)
    }

    @Test func longTitlesAreCutAtAWord() {
        let long = Array(repeating: "word", count: 60).joined(separator: " ")
        let text = WalkCard.brief(long, words: 28, chars: 160)
        #expect(text.hasSuffix(", and more"))
        #expect(text.count < 180)
        #expect(WalkCard.brief("short one", words: 28) == "short one")
    }

    @Test func commandsThatNeverDecideAreSafeOnAnyCard() {
        let c = card(approval())
        #expect(c.outcome(for: .next) == .skip)
        #expect(c.outcome(for: .repeatCard) == .again)
        #expect(c.outcome(for: .stopWalking) == .stop)
        #expect(c.outcome(for: .option(1)) == .say("This one isn't a question. Say approve or deny."))
    }

    // MARK: Queue

    func cards(_ ids: String...) -> [WalkCard] {
        ids.map { card(approval(request: $0), session: "s\($0)") }
    }

    @Test func cardsAreTakenInInboxOrder() {
        var q = InboxWalkQueue()
        q.sync(cards("a", "b", "c"))
        #expect(q.advance()?.request == "a")
        q.finish()
        #expect(q.advance()?.request == "b")
        q.finish()
        #expect(q.advance()?.request == "c")
        q.finish()
        #expect(q.advance() == nil)
        #expect(q.isEmpty)
    }

    @Test func aNewCardNeverJumpsTheOneBeingRead() {
        var q = InboxWalkQueue()
        q.sync(cards("a", "b"))
        #expect(q.advance()?.request == "a")
        // A more urgent card arrives first in the Inbox while "a" is being read.
        let gone = q.sync(cards("z", "a", "b"))
        #expect(!gone)
        #expect(q.current?.request == "a")
        #expect(q.pending.map(\.request) == ["z", "b"])
        // The Inbox order decides among the cards not yet read.
        q.finish()
        #expect(q.advance()?.request == "z")
    }

    @Test func nextSkipsWithoutReadingItAgain() {
        var q = InboxWalkQueue()
        q.sync(cards("a", "b"))
        _ = q.advance()
        q.skip()
        #expect(q.skippedCount == 1)
        #expect(q.advance()?.request == "b")
        q.finish()
        #expect(q.advance() == nil)
        // Still in the Inbox, so still skipped; gone from it, forgotten.
        q.sync(cards("a"))
        #expect(q.advance() == nil)
        q.sync([])
        #expect(q.skippedCount == 0)
    }

    @Test func aDecidedCardIsNotReadAgainWhileTheInboxStillShowsIt() {
        var q = InboxWalkQueue()
        q.sync(cards("a"))
        _ = q.advance()
        q.finish()
        q.sync(cards("a"))  // the answer hasn't reached the Inbox yet
        #expect(q.advance() == nil)
        #expect(q.isEmpty)
    }

    @Test func aCardAnsweredElsewhereDropsOutAndTheWalkMovesOn() {
        var q = InboxWalkQueue()
        q.sync(cards("a", "b"))
        _ = q.advance()
        #expect(q.sync(cards("b")))
        #expect(q.current == nil)
        #expect(q.advance()?.request == "b")
    }

    @Test func onlyCardsThatComeAfterTheStartAreArrivals() {
        var q = InboxWalkQueue()
        q.sync(cards("a"))
        #expect(q.takeArrivals().isEmpty)
        _ = q.advance()
        q.finish()
        #expect(q.advance() == nil)
        q.sync(cards("b"))
        #expect(q.takeArrivals().map(\.request) == ["b"])
        #expect(q.takeArrivals().isEmpty)
        #expect(q.advance()?.request == "b")
    }

    @Test func aWaitingCardIsANewCardWhenTheSessionChanges() {
        let first = card(nil, reply: "Done.", updated: 100)
        let later = card(nil, reply: "Now what?", updated: 200)
        #expect(first.id != later.id)
        var q = InboxWalkQueue()
        q.sync([first])
        _ = q.advance()
        q.skip()
        q.sync([later])
        #expect(q.advance()?.id == later.id)
    }
}
