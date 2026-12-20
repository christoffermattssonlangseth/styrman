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
        // "for" is not a number: it is too easily heard in other talk.
        #expect(InboxWalkCommand.parse("for") == nil)
        // Words inside a longer sentence never count.
        #expect(InboxWalkCommand.parse("approve only if the tests pass") == nil)
        #expect(InboxWalkCommand.parse("option two and then three") == nil)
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
                      permission: p, title: title, command: p?.tool.input["command"]?.string,
                      replyText: reply, canDecide: canDecide)
    }

    @Test func anApprovalIsReadWithWhoWhatAndTheWordsToSay() {
        let c = card(approval())
        #expect(c.spoken() == "Claude in styrman wants to run: swift test. Say approve or deny.")
        // Approving is read back first; only "confirm" sends it.
        #expect(c.outcome(for: .approve) == .ask(option: "allow", said: "Approved.", readback: "Approve swift test? Say confirm."))
        #expect(c.outcome(for: .deny) == .send(option: "reject", said: "Denied."))
        let named = WalkCard.make(sessionId: "s", updatedMs: 1, agent: "Codex", repo: "lunta", machine: "Studio Mac",
                                  permission: approval(), title: "ls", replyText: nil, canDecide: true)
        #expect(named.spoken(intro: "2 cards need you.").hasPrefix("2 cards need you. Codex in lunta on Studio Mac wants to run"))
    }

    @Test func aQuestionIsReadWithNumberedOptionsAndAnsweredByNumber() {
        let c = card(question(["Now", "Later", "After the review"]))
        #expect(c.spoken() == "Claude in styrman asks: When should it ship? 1, Now. 2, Later. 3, After the review. Say the number.")
        guard case .ask(let option, let said, let readback) = c.outcome(for: .option(2)) else { Issue.record("not asked"); return }
        #expect(AgentQuestion.answers(in: option) == ["When should it ship?": "Later"])
        #expect(said == "Answered Later.")
        #expect(readback == "Answer Later? Say confirm.")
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

    @Test func onlyKnownSafeCommandsCanBeApprovedByVoice() {
        for cmd in ["git status", "git diff HEAD", "ls -la", "cargo test -p styrd", "swift test", "npm run build",                     "git branch -a", "rg walk Sources"] {
            #expect(card(approval(cmd), title: cmd).decidableByVoice, "\(cmd)")
        }
        for cmd in ["rm -rf build", "git push --force origin main", "git reset --hard HEAD~3", "git restore Sources/Foo.swift",
                    "git checkout .", "git diff --output=x.patch", "git log --exec=x", "ls src/views", "cat ../secrets.txt", "sudo make install", "psql -c 'drop table users'", "cat notes | sh", "ls > out.txt",
                    "echo $(whoami)", "ls; rm x", "cargo test && rm x", "FOO=1 cargo test", "rg --pre ./x walk .",
                    "git diff --ext-diff", "git branch -D old", "scripts/check defaults --update", "cargo test --config x=y", "curl example.com",
                    "make install", "find . -delete"] {
            let c = card(approval(cmd), title: cmd)
            #expect(!c.decidableByVoice, "\(cmd)")
            #expect(c.outcome(for: .approve) == .say("Look at your phone for this one."))
            #expect(c.outcome(for: .deny) == .say("Look at your phone for this one."))
        }
        #expect(!card(approval("Delete notes.txt", kind: .delete), title: "Delete notes.txt").decidableByVoice)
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

    @Test func aCommandThatDoesNotFitTheSpokenSummaryIsLeftToTheScreen() {
        // A harmless-looking start, then more: the whole text must be read to approve it.
        let long = "ls " + Array(repeating: "folder", count: 40).joined(separator: " ")
        let c = card(approval(long), title: long)
        #expect(!c.decidableByVoice)
        #expect(c.spoken().contains("too long to read out"))
        #expect(!c.spoken().contains(long))
    }

    @Test func theCdOfTheSessionFolderIsTheOnlyPrefixThatIsLeftOut() {
        let raw = "cd /Users/me/styrman && cargo test"
        let p = approval(raw)
        let c = card(p, title: "cargo test")
        #expect(c.decidableByVoice)
        #expect(c.spokenCommand == "cargo test")
        #expect(WalkCardCheck.stillSafe(c, p))
        // Another command behind the same shown title is not what was read.
        let other = approval("cd /x && rm -rf y && cargo test")
        #expect(!card(other, title: "cargo test").decidableByVoice)
        let changed = approval("rm -rf /")
        #expect(!WalkCardCheck.stillSafe(c, changed))
        #expect(!SpokenSafe.allows("cd /Users/me/styrman && cargo test"))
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
        let r1 = q.advance()
        #expect(r1?.request == "a")
        q.finish()
        let r2 = q.advance()
        #expect(r2?.request == "b")
        q.finish()
        let r3 = q.advance()
        #expect(r3?.request == "c")
        q.finish()
        let r4 = q.advance()
        #expect(r4 == nil)
        #expect(q.isEmpty)
    }

    @Test func aNewCardNeverJumpsTheOneBeingRead() {
        var q = InboxWalkQueue()
        q.sync(cards("a", "b"))
        let r5 = q.advance()
        #expect(r5?.request == "a")
        // A more urgent card arrives first in the Inbox while "a" is being read.
        let gone = q.sync(cards("z", "a", "b"))
        #expect(!gone)
        #expect(q.current?.request == "a")
        #expect(q.pending.map(\.request) == ["z", "b"])
        // The Inbox order decides among the cards not yet read.
        q.finish()
        let r6 = q.advance()
        #expect(r6?.request == "z")
    }

    @Test func nextSkipsWithoutReadingItAgain() {
        var q = InboxWalkQueue()
        q.sync(cards("a", "b"))
        _ = q.advance()
        q.skip()
        #expect(q.skippedCount == 1)
        let r7 = q.advance()
        #expect(r7?.request == "b")
        q.finish()
        let r8 = q.advance()
        #expect(r8 == nil)
        // Still in the Inbox, so still skipped; gone from it, forgotten.
        q.sync(cards("a"))
        let r9 = q.advance()
        #expect(r9 == nil)
        q.sync([])
        #expect(q.skippedCount == 0)
    }

    @Test func aDecidedCardIsNotReadAgainWhileTheInboxStillShowsIt() {
        var q = InboxWalkQueue()
        q.sync(cards("a"))
        _ = q.advance()
        q.finish()
        q.sync(cards("a"))  // the answer hasn't reached the Inbox yet
        let r10 = q.advance()
        #expect(r10 == nil)
        #expect(q.isEmpty)
    }

    @Test func aCardAnsweredElsewhereDropsOutAndTheWalkMovesOn() {
        var q = InboxWalkQueue()
        q.sync(cards("a", "b"))
        _ = q.advance()
        let r11 = q.sync(cards("b"))
        #expect(r11)
        #expect(q.current == nil)
        let r12 = q.advance()
        #expect(r12?.request == "b")
    }

    @Test func onlyCardsThatComeAfterTheStartAreArrivals() {
        var q = InboxWalkQueue()
        q.sync(cards("a"))
        let r13 = q.takeArrivals()
        #expect(r13.isEmpty)
        _ = q.advance()
        q.finish()
        let r14 = q.advance()
        #expect(r14 == nil)
        q.sync(cards("b"))
        let r15 = q.takeArrivals()
        #expect(r15.map(\.request) == ["b"])
        let r16 = q.takeArrivals()
        #expect(r16.isEmpty)
        let r17 = q.advance()
        #expect(r17?.request == "b")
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
        let r18 = q.advance()
        #expect(r18?.id == later.id)
    }

    @Test func everyOpenRequestOfASessionIsItsOwnCard() {
        var q = InboxWalkQueue()
        let first = card(approval(request: "r1"), session: "s")
        let second = card(approval("git status", request: "r2"), title: "git status", session: "s")
        q.sync([first])
        _ = q.advance()
        // A second request in the same session arrives while the first is read.
        let r19 = q.sync([first, second])
        #expect(!r19)
        #expect(q.current?.request == "r1")
        #expect(q.pending.map(\.request) == ["r2"])
        let r20 = q.takeArrivals()
        #expect(r20.map(\.request) == ["r2"])
        q.finish()
        let r21 = q.advance()
        #expect(r21?.request == "r2")
    }

    @MainActor @Test func onlyOneWalkModeRunsAtATime() {
        final class Mode {}
        let a = Mode(), b = Mode()
        var stopped: [String] = []
        WalkExclusive.claim(a) { stopped.append("a") }
        WalkExclusive.claim(b) { stopped.append("b") }
        #expect(stopped == ["a"])
        WalkExclusive.release(a)  // not the owner: nothing changes
        WalkExclusive.claim(a) { stopped.append("a") }
        #expect(stopped == ["a", "b"])
        WalkExclusive.release(a)
    }

    // MARK: Confirm, safe list, audio, playback

    @Test func onlyTheWholeWordConfirmConfirms() {
        #expect(InboxWalkCommand.parse("Confirm.") == .confirm)
        #expect(InboxWalkCommand.parse("confirm and push it") == nil)
        #expect(InboxWalkCommand.parse("yes") == nil)
        let c = card(approval("git status"), title: "git status")
        // Approve is read back (the exact spoken command), deny is sent at once.
        #expect(c.outcome(for: .approve) == .ask(option: "allow", said: "Approved.", readback: "Approve git status? Say confirm."))
        #expect(c.outcome(for: .deny) == .send(option: "reject", said: "Denied."))
        // A bare "confirm" with nothing waiting does nothing.
        #expect(c.outcome(for: .confirm) == .say("There is nothing to confirm."))
    }

    @Test func theGateIsTheExactTextThatIsSpoken() {
        // Speech cleanup shortens paths, so the heard path would differ from the approved one.
        #expect(SpeechText.clean("cat src/views/App.swift") != "cat src/views/App.swift")
        #expect(!SpokenSafe.allows("cat src/views/App.swift"))
        #expect(!SpokenSafe.allows("ls ../.."))
        #expect(SpokenSafe.allows("cat Package.swift"))
        #expect(SpokenSafe.allows("git log -5"))
        // Options that carry a value or write: any with "=", "output" or "exec".
        for flag in ["--output=x", "--output", "--exec", "-exec", "--foo=bar", "--outputfile", "--no-exec-path"] {
            #expect(SpokenSafe.riskyFlag(flag), "\(flag)")
            #expect(!SpokenSafe.allows("git diff \(flag)"), "\(flag)")
        }
        #expect(!SpokenSafe.riskyFlag("-la"))
        #expect(!SpokenSafe.riskyFlag("origin"))
    }

    @Test func aReadingThatWasCutOffIsNotFinishedAndNeverLeadsToListening() {
        #expect(WalkReadEnd.decide(finished: true, needsFinish: true, interrupts: 0) == .proceed)
        #expect(WalkReadEnd.decide(finished: false, needsFinish: true, interrupts: 0) == .retry)
        #expect(WalkReadEnd.decide(finished: false, needsFinish: true, interrupts: 1) == .retry)
        #expect(WalkReadEnd.decide(finished: false, needsFinish: true, interrupts: 2) == .giveUp)
        // A confirmation like "Approved." need not be heard to the end.
        #expect(WalkReadEnd.decide(finished: false, needsFinish: false, interrupts: 0) == .proceed)
    }

    @Test func approvedIsSaidOnlyForThisPhonesOwnMatchingAnswer() {
        let mine = Resolver.phone("dev1")
        func v(_ outcome: PermissionOutcome?, _ by: Resolver = mine) -> InboxWalkConfirm.Verdict {
            InboxWalkConfirm.verdict(resolution: outcome.map { ($0, by) }, sentOption: "allow", deviceId: "dev1", said: "Approved.")
        }
        #expect(v(nil) == .pending)
        #expect(v(.selected(option: "allow", kind: .allowOnce)) == .confirmed("Approved."))
        // Another phone denied it; or this phone, with another option; or the terminal.
        #expect(v(.selected(option: "reject", kind: .rejectOnce), .phone("dev2"))
                == .other("Not as you said: it was denied from another phone."))
        #expect(v(.selected(option: "allow", kind: .allowOnce), .phone("dev2"))
                == .other("Not as you said: it was approved from another phone."))
        #expect(v(.selected(option: "reject", kind: .rejectOnce))
                == .other("Not as you said: it was denied from this phone, with another answer."))
        #expect(v(.selected(option: "allow", kind: .allowOnce), .terminal)
                == .other("Not as you said: it was approved in the terminal."))
        #expect(v(.cancelled, .daemon) == .other("That request was closed."))
        #expect(v(.timedOut, .daemon) == .other("That request timed out."))
        #expect(v(.sentUnconfirmed(option: "allow")) == .other("The answer was sent but not confirmed. Look at your phone."))
    }

    @Test func aLateCallbackFromAnOldUtteranceCountsForNothing() {
        final class Marker {}
        let old = Marker(), current = Marker(), other = Marker()
        var t = UtteranceTracker()
        t.add(ObjectIdentifier(old))
        t.reset()  // the old reading was stopped
        t.add(ObjectIdentifier(current))
        // The old one's cancel arrives late: ignored, and the new reading is not cut off by it.
        let r22 = t.ended(ObjectIdentifier(old), completed: false)
        #expect(!r22)
        #expect(!t.cutOff)
        let r23 = t.ended(ObjectIdentifier(other), completed: true)
        #expect(!r23)
        let r24 = t.ended(ObjectIdentifier(current), completed: true)
        #expect(r24)
        #expect(!t.cutOff)
        // The same one reported twice counts once.
        let r25 = t.ended(ObjectIdentifier(current), completed: true)
        #expect(!r25)
        // A cut-off utterance of the current reading is noticed.
        t.reset()
        t.add(ObjectIdentifier(current))
        let r26 = t.ended(ObjectIdentifier(current), completed: false)
        #expect(r26)
        #expect(t.cutOff)
    }
}
