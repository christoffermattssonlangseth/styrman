import Foundation
import Testing
@testable import Styrman

@Suite struct BriefTests {
    private func session(
        _ id: String,
        agent: String = "claude",
        status: String = "waiting",
        helperOf: String? = nil,
        acceptsPrompts: Bool = true,
        createdMs: Int64 = 1_000,
        cwd: String? = "/tmp/styrman"
    ) throws -> SessionSummary {
        let helperField = helperOf.map { #","helper_of":"\#($0)""# } ?? ""
        let cwdField = cwd.map { #","cwd":"\#($0)""# } ?? ""
        let json = #"{"id":"\#(id)","agent":"\#(agent)","native_id":"n-\#(id)","title":"\#(id)","shared":true,"status":"\#(status)","created_ms":\#(createdMs),"updated_ms":\#(createdMs),"last_seq":1,"accepts_prompts":\#(acceptsPrompts)\#(helperField)\#(cwdField)}"#
        return try JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
    }

    @Test func membersPlacesLeadFirstThenHelpersByCreationTime() throws {
        let h2 = try session("h2", agent: "antigravity", helperOf: "lead", createdMs: 300)
        let other = try session("other", agent: "codex", createdMs: 100)
        let otherHelper = try session("oh", agent: "claude", helperOf: "other", createdMs: 250)
        let lead = try session("lead", agent: "claude", createdMs: 200)
        let h1 = try session("h1", agent: "codex", helperOf: "lead", createdMs: 250)

        let members = BriefModel.members(lead: "lead", in: [h2, other, otherHelper, lead, h1])
        #expect(members.map(\.id) == ["lead", "h1", "h2"])
    }

    @Test func agentsSentTheGoalByHandJoinAndCandidatesAreTheRest() throws {
        let lead = try session("lead", createdMs: 100)
        let helper = try session("h", helperOf: "lead", createdMs: 200)
        let added = try session("added", agent: "codex", createdMs: 300, cwd: "/elsewhere")
        let sameRepo = try session("same", agent: "antigravity", createdMs: 50)
        let elsewhere = try session("far", agent: "codex", createdMs: 400, cwd: "/elsewhere")
        let mute = try session("mute", acceptsPrompts: false)
        let brief = Brief(session: "lead", text: "goal", rev: 1, updatedMs: 1, sent: ["lead": 1, "added": 1])
        let all = [lead, helper, added, sameRepo, elsewhere, mute]

        let members = BriefModel.members(lead: "lead", in: all, brief: brief)
        #expect(members.map(\.id) == ["lead", "h", "added"])
        let candidates = BriefModel.candidates(lead: lead, members: members, in: all)
        #expect(candidates.map(\.id) == ["same", "far"])
    }

    @Test func sendTargetsIncludesOnlyPromptAcceptingMembers() throws {
        let lead = try session("lead", acceptsPrompts: true)
        let h1 = try session("h1", helperOf: "lead", acceptsPrompts: false)
        let h2 = try session("h2", helperOf: "lead", acceptsPrompts: true)

        #expect(BriefModel.sendTargets(for: [lead, h1, h2]) == ["lead", "h2"])
    }

    @Test func goalSpendLineIncludesEndedAndAddedHelpers() throws {
        var lead = try session("lead")
        lead.tokenUsage = TokenUsage(input: 100, estimatedUsd: 1.10)
        var ended = try session("ended", status: "done", helperOf: "lead")
        ended.tokenUsage = TokenUsage(output: 50, estimatedUsd: 2.00)
        var added = try session("added")
        added.tokenUsage = TokenUsage(cacheRead: 25, cacheWrite: 10, estimatedUsd: 1.10)
        var unrelated = try session("unrelated")
        unrelated.tokenUsage = TokenUsage(output: 1_000, estimatedUsd: 50)
        let brief = Brief(session: "lead", text: "Ship it", rev: 1, updatedMs: 1, sent: ["added": 1])
        let members = BriefModel.members(lead: lead.id, in: [unrelated, added, ended, lead], brief: brief)
        let spend = GoalSpend(lead: lead.id, members: members)
        #expect(spend.line == "Goal: $4.20 · lead $1.10 · 2 helpers $3.10")
        #expect(spend.totalTokens == 185)

        added.tokenUsage = TokenUsage(cacheRead: 25, hasUnpricedModels: true)
        let partial = GoalSpend(lead: lead.id, members: [lead, added])
        #expect(partial.line == "Goal: $1.10+ · lead $1.10 · 1 helper unpriced · spend partly unknown")
        #expect(partial.totalTokens == 125)
    }

    @Test func aFreshLeadKeepsItsPriorSpendAndNestedHelpers() throws {
        let fresh = try session("fresh", createdMs: 200)
        var old = try session("old", status: "done", createdMs: 100)
        old.tokenUsage = TokenUsage(input: 100, estimatedUsd: 1.10)
        let helper = try session("helper", helperOf: "fresh", createdMs: 300)
        var grandchild = try session("grandchild", status: "done", helperOf: "helper", createdMs: 400)
        grandchild.tokenUsage = TokenUsage(output: 50, estimatedUsd: 2)
        let all = [grandchild, old, helper, fresh]
        let brief = Brief(session: fresh.id, text: "Ship it", rev: 1, updatedMs: 1, sent: [:],
                          priorLeads: [old.id])

        let members = BriefModel.members(lead: fresh.id, in: all, brief: brief)
        #expect(members.map(\.id) == ["fresh", "old", "helper", "grandchild"])
        #expect(BriefModel.lead(for: grandchild.id, in: all, briefs: [fresh.id: brief]) == fresh.id)
        #expect(BriefModel.lead(for: old.id, in: all, briefs: [fresh.id: brief]) == fresh.id)
        let spend = GoalSpend(lead: fresh.id, members: members, priorLeads: [old.id])
        #expect(spend.line == "Goal: $3.10 · lead $1.10 · 2 helpers $2.00")
        #expect(spend.totalTokens == 150)
    }

    @Test func goalPermitDecodesAndSaysWhatItAllows() throws {
        let brief = try JSONDecoder().decode(Brief.self, from: Data(#"""
        {"session":"lead","text":"Ship it","rev":1,"updated_ms":1,"sent":{},
         "permit":{"id":"P","state":"granted","checks":["cargo test"],"proposed_ms":1,"decided_ms":2,"answered":2,
                   "recent":[{"session":"h1","at_ms":3,"action":"cargo test"}]}}
        """#.utf8))
        let permit = try #require(brief.permit)
        #expect(permit.state == .granted)
        #expect(permit.recent.first?.action == "cargo test")
        #expect(permit.allowances == ["Edit files in their own worktree", "Commit there (git add, git commit -m)",
                                       "Run exactly: cargo test"])
        #expect(GoalPermit.statusLine(permit.state, answered: permit.answered) == "Allowed for this goal · 2 requests answered")
        #expect(permit.state(leadEnded: true) == .ended)
        #expect(permit.state(leadEnded: false) == .granted)

        // An older daemon sends none; a newer one may send a state this app doesn't know.
        let old = try JSONDecoder().decode(Brief.self, from: Data(
            #"{"session":"lead","text":"Ship it","rev":1,"updated_ms":1,"sent":{}}"#.utf8))
        #expect(old.permit == nil)
        let newer = try JSONDecoder().decode(GoalPermit.self, from: Data(
            #"{"id":"P","state":"paused","proposed_ms":1}"#.utf8))
        #expect(newer.state == .unknown)
        #expect(newer.checks.isEmpty && newer.answered == 0)

        let sent = try JSONSerialization.jsonObject(with: JSONEncoder().encode(
            ClientMsg.setGoalPermit(session: "lead", permit: "P", allow: true))) as? NSDictionary
        #expect(sent == ["type": "set_goal_permit", "session": "lead", "permit": "P", "allow": true])
    }

    @Test func revStateCoversNoBriefNotSentBehindWorkingAndCurrent() throws {
        let lead = try session("lead", status: "waiting")
        let working = try session("work", status: "working", helperOf: "lead")
        let brief = Brief(
            session: "lead",
            text: "Ship Goal Brief",
            rev: 3,
            updatedMs: 5_000,
            sent: ["lead": 3, "old": 2, "work": 3]
        )

        #expect(BriefModel.revState(brief: nil, member: lead, hasAnswer: true) == .none)

        let unsent = try session("fresh", status: "waiting", helperOf: "lead")
        let unsentState = BriefModel.revState(brief: brief, member: unsent, hasAnswer: false)
        #expect(unsentState == .notSent(current: 3))
        #expect(unsentState.badgeText == "not sent")
        #expect(unsentState.isStale)
        #expect(unsentState.note == "rev 3 not sent yet")

        let behind = try session("old", status: "waiting", helperOf: "lead")
        let behindState = BriefModel.revState(brief: brief, member: behind, hasAnswer: true)
        #expect(behindState == .behind(sent: 2, current: 3))
        #expect(behindState.badgeText == "rev 2")
        #expect(behindState.isStale)
        #expect(behindState.note == "working from rev 2 — rev 3 not sent yet")

        let workingWithAnswer = BriefModel.revState(brief: brief, member: working, hasAnswer: true)
        #expect(workingWithAnswer == .workingOnLatest(rev: 3, hasAnswer: true))
        #expect(workingWithAnswer.badgeText == "rev 3")
        #expect(!workingWithAnswer.isStale)
        #expect(workingWithAnswer.note == "rev 3 sent; answer below may predate it")

        let workingNoAnswer = BriefModel.revState(brief: brief, member: working, hasAnswer: false)
        #expect(workingNoAnswer == .workingOnLatest(rev: 3, hasAnswer: false))
        #expect(workingNoAnswer.note == nil)

        let current = BriefModel.revState(brief: brief, member: lead, hasAnswer: true)
        #expect(current == .current(rev: 3))
        #expect(current.badgeText == "rev 3")
        #expect(!current.isStale)
        #expect(current.note == nil)
    }

    @Test func adoptionRowsUseRevisionReceiptsAndReplies() throws {
        let payload = """
        {"session":"lead","text":"New goal","rev":4,"updated_ms":1000,
         "sent":{"lead":4,"helper":4,"old":2},
         "adoption":{"picked_up":{"lead":4,"helper":2},"answered":{"lead":4,"helper":2},
                     "previous_text":{"2":"Old goal"}}}
        """
        let brief = try JSONDecoder().decode(Brief.self, from: Data(payload.utf8))
        let lead = try session("lead")
        let leadRow = BriefModel.revState(brief: brief, member: lead, hasAnswer: false)
        #expect(leadRow.badgeText == "rev 4 · picked up · answered")
        #expect(!leadRow.isStale)

        let helper = try session("helper")
        let helperRow = BriefModel.revState(brief: brief, member: helper, hasAnswer: true)
        #expect(helperRow.badgeText == "rev 2 · behind by 2")
        #expect(helperRow.note == "rev 4 sent · awaiting pickup")
        #expect(helperRow.isStale)
        #expect(helperRow.previousRevision == 2)
        #expect(brief.adoption?.previousText["2"] == "Old goal")

        let old = try session("old")
        let oldRow = BriefModel.revState(brief: brief, member: old, hasAnswer: true)
        #expect(oldRow.badgeText == "rev 2 · pickup unknown")
        #expect(!oldRow.isStale)
        #expect(oldRow.previousRevision == nil)

        let unsent = try session("unsent")
        let unsentRow = BriefModel.revState(brief: brief, member: unsent, hasAnswer: false)
        #expect(unsentRow.badgeText == "pickup unknown")
        #expect(unsentRow.note == "rev 4 not sent yet")
        #expect(!unsentRow.isStale)

        let justPickedUp = BriefRevState.tracked(sent: 4, pickedUp: 4, answered: 2, current: 4)
        #expect(justPickedUp.badgeText == "rev 4 · picked up")
    }

    @Test func resendFeedbackUsesDaemonCountsAndSkipReasons() throws {
        let payload = """
        {"queued":2,"waiting":1,"awaiting_pickup":0,
         "skipped":[{"member":"other","reason":"Not allowed."}]}
        """
        let result = try JSONDecoder().decode(BriefResendResult.self, from: Data(payload.utf8))
        #expect(result.summary == "Queued for 2 · Waiting: 1 working · Skipped: 1")
        #expect(result.skipped.first?.member == "other")
        #expect(result.skipped.first?.reason == "Not allowed.")
    }

    @Test func goalDiffShowsOnlyChangedLinesAndCapsThePreview() throws {
        #expect(BriefDiff.preview(from: "Same\nOld\nEnd", to: "Same\nNew\nEnd") == "- Old\n+ New")
        #expect(BriefDiff.preview(from: "Same", to: "Same") == nil)

        let added = (1...30).map { "Added \($0)" }.joined(separator: "\n")
        let diff = try #require(BriefDiff.preview(from: "Same", to: "Same\n" + added))
        let lines = diff.split(separator: "\n")
        #expect(lines.count == BriefDiff.maxLines)
        #expect(lines.first == "+ Added 1")
        #expect(lines.last == "…")

        let longLine = try #require(BriefDiff.preview(from: "Same", to: "Same\n" + String(repeating: "a", count: 300)))
        #expect(longLine.count == BriefDiff.maxLineLength)
        #expect(longLine.hasSuffix("…"))
    }

    @Test func titleUsesLeadRepoNameWithFallback() throws {
        let lead = try session("lead", cwd: "/Users/dev/work/styrman")
        #expect(BriefModel.title(lead: lead) == "styrman")
        #expect(BriefModel.title(lead: nil) == "Brief")
    }

    @Test func usesColumnsRequiresAtLeastTwoMembersAndWideWidth() {
        #expect(!BriefModel.usesColumns(memberCount: 0, availableWidth: 1000))
        #expect(!BriefModel.usesColumns(memberCount: 1, availableWidth: 1000))
        #expect(!BriefModel.usesColumns(memberCount: 2, availableWidth: 699))
        #expect(BriefModel.usesColumns(memberCount: 2, availableWidth: 700))
        #expect(BriefModel.usesColumns(memberCount: 3, availableWidth: 1200))
    }

    @Test @MainActor func replyStatusFollowsTheTrackedPrompt() {
        let timeline = SessionTimeline(sessionId: "lead")
        timeline.addPending("An earlier reply", outbox: true)
        let id = timeline.addPending("Current reply", outbox: true)
        func status() -> BriefReplyStatus? {
            BriefReplyStatus(pending: timeline.pending.first { $0.id == id })
        }

        #expect(status()?.label == "Sends when your Mac is connected")
        _ = timeline.prepareRetry(id)
        #expect(status()?.label == "Sending…")
        timeline.markUnconfirmed(id)
        #expect(status()?.label == "Delivery unconfirmed")
        timeline.markQueued("Current reply", id: id.uuidString)
        #expect(status()?.label.hasPrefix("Queued on Mac") == true)
        timeline.markDelivered("Current reply", id: id.uuidString)
        #expect(status()?.label == "Sent")
        #expect(timeline.markFailed(id: id.uuidString, "session ended"))
        #expect(status()?.label == "Not sent: session ended")
        timeline.dropPending("Current reply", promptId: id.uuidString)
        #expect(status() == nil)
    }
}
