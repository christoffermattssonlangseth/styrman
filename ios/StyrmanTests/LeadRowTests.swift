import Foundation
import Testing
@testable import Styrman

@Suite("LeadRow")
struct LeadRowTests {
    private func make(
        _ id: String, cwd: String = "/w/harbor", status: String = "working", role: String? = nil,
        helperOf: String? = nil, updated: Int64 = 2_000, ownRepo: String? = nil, name: String? = nil,
        terminalMenuOpen: Bool = false, created: Int64 = 1_000
    ) -> SessionSummary {
        var obj: [String: Any] = [
            "id": id, "agent": "claude", "native_id": "n-\(id)", "cwd": cwd, "shared": true,
            "status": status, "created_ms": created, "updated_ms": updated, "last_seq": 1,
            "terminal_menu_open": terminalMenuOpen,
        ]
        if let role { obj["role"] = role }
        if let helperOf { obj["helper_of"] = helperOf }
        if let ownRepo { obj["own_branch_repo"] = ownRepo }
        if let name { obj["name"] = name }
        return try! JSONDecoder().decode(SessionSummary.self, from: JSONSerialization.data(withJSONObject: obj))
    }

    @Test func noLeadMeansNoRow() {
        #expect(LeadIndex.build(from: []).row == nil)
        #expect(LeadIndex.build(from: [make("a"), make("b", status: "waiting")]).row == nil)
        // A finished lead is not pinned.
        #expect(LeadIndex.build(from: [make("l", status: "done", role: "lead"), make("a")]).row == nil)
        #expect(!LeadIndex.hasLead(in: [make("a")]))
        #expect(LeadIndex.none.row == nil)
    }

    @Test func theNewestLeadIsPinnedAndOlderOnesFoldIntoItsRow() throws {
        // The old Lead is still the busiest (updated last), but the new one was started later.
        let old = make("old", cwd: "/home/me", status: "working", role: "lead", updated: 9_000, name: "Kapten", created: 1_000)
        let new = make("new", cwd: "/home/me", status: "working", role: "lead", updated: 3_000, name: "Kapten", created: 5_000)
        let other = make("a", cwd: "/w/harbor", status: "working")
        let done = make("gone", status: "done", role: "lead", created: 100)
        let index = LeadIndex.build(from: [old, other, new, done])
        let row = try #require(index.row)
        #expect(row.session.id == "new")
        #expect(row.earlier.map(\.id) == ["old"])
        #expect(row.earlierTitle(old) == "Earlier Kapten")
        // Neither Lead is a normal list row; ordinary sessions and finished Leads stay.
        #expect(index.filter([old, other, new, done], repo: nil).map(\.id) == ["a", "gone"])
        #expect(index.filter([old, other, new, done], repo: nil, includePinnedLead: true).map(\.id) == ["a", "new", "gone"])
        #expect(index.filter([old, other, new, done], repo: "/w/harbor").map(\.id) == ["a", "gone"])
        // Leads are not counted as repo work.
        #expect(row.repos.map(\.repo) == ["/w/harbor"])
    }

    @Test func aSingleLeadHasNoEarlierRows() throws {
        let only = make("l", role: "lead")
        let row = try #require(LeadIndex.build(from: [only]).row)
        #expect(row.earlier.isEmpty)
    }

    @Test func liveLeadFindsTheRunningLeadAndItsId() {
        #expect(LeadIndex.liveLead(in: [make("a")]) == nil)
        #expect(LeadIndex.liveLead(in: [make("l", status: "done", role: "lead", name: "Kapten")]) == nil)
        #expect(LeadIndex.liveLead(in: [make("l", role: "lead", name: "Kapten")])?.name == "Kapten")
        #expect(LeadIndex.liveLead(in: [make("l", role: "lead")])?.name == "Lead")
        #expect(LeadIndex.liveLead(in: [make("old", role: "lead", created: 1), make("new", role: "lead", created: 9)])?.id == "new")
    }

    @Test func aReplacedLeadThatEndedStaysInTheRowNotInTheList() throws {
        let ended = make("old", status: "done", role: "lead", updated: 6_000, name: "Kapten", created: 1_000)
        let older = make("ancient", status: "done", role: "lead", updated: 900, created: 100)
        let new = make("new", status: "working", role: "lead", updated: 6_500, name: "Kapten", created: 5_000)
        let sessions = [ended, older, new]
        let index = LeadIndex.build(from: sessions)
        #expect(index.row?.earlier.map(\.id) == ["old"])
        // An older, long-finished Lead is an ordinary session, as before.
        #expect(index.filter(sessions, repo: nil).map(\.id) == ["ancient"])
    }

    @Test func roleDecodesAndIsOptional() {
        #expect(make("l", role: "lead").role == "lead")
        #expect(make("a").role == nil)
    }

    @Test func titleUsesTheSessionNameOrLead() {
        let named = make("l", role: "lead", name: "Captain Nimbus")
        #expect(LeadIndex.build(from: [named]).row?.title == "Captain Nimbus")
        let unnamed = make("l", role: "lead")
        #expect(LeadIndex.build(from: [unnamed]).row?.title == "Lead")
        let blank = make("l", role: "lead", name: "")
        #expect(LeadIndex.build(from: [blank]).row?.title == "Lead")
    }

    @Test func countsPerRepoByFullPath() throws {
        let sessions = [
            make("l", cwd: "/home/me", role: "lead"),
            make("a", cwd: "/w/harbor", status: "working"),
            make("b", cwd: "/w/harbor", status: "needs_approval"),
            make("c", cwd: "/w/harbor", status: "waiting", helperOf: "a"),
            make("d", cwd: "/w/beacon", status: "working"),
            make("e", cwd: "/w/beacon", status: "working"),
            make("f", cwd: "/w/beacon", status: "done"),
            // A worktree counts for its repo; a subfolder counts under it too.
            make("g", cwd: "/w/wt/harbor-fix", status: "working", ownRepo: "/w/harbor"),
            make("h", cwd: "/w/harbor/ios", status: "working"),
        ]
        let row = try #require(LeadIndex.build(from: sessions).row)
        #expect(row.session.id == "l")
        #expect(row.repos == [
            LeadRepoLine(repo: "/w/harbor", title: "harbor", working: 3, needYou: 1),
            LeadRepoLine(repo: "/w/beacon", title: "beacon", working: 2, needYou: 0),
        ])
        #expect(row.repos[0].detail == "3 working · 1 needs you")
        #expect(LeadRepoLine(repo: "/x", title: "x", working: 0, needYou: 1).detail == "1 needs you")
        #expect(LeadRepoLine(repo: "/x", title: "x", working: 0, needYou: 0).detail == "idle")
    }

    @Test func worktreesInsideGitGroupUnderTheMainRepo() throws {
        let sessions = [
            make("lead", role: "lead"),
            make("main"),
            make("claude", cwd: "/w/harbor/.git/claude-wt/topic/ios"),
            make("styrman", cwd: "/w/harbor/.git/styrman-worktrees/another"),
            make("branch", cwd: "/w/external/topic", ownRepo: "/w/harbor/.git/other/topic/"),
        ]
        let index = LeadIndex.build(from: sessions)
        let row = try #require(index.row)
        #expect(row.repos == [LeadRepoLine(repo: "/w/harbor", title: "harbor", working: 4, needYou: 0)])
        #expect(index.filter(sessions, repo: "/w/harbor").map(\.id) == ["main", "claude", "styrman", "branch"])
    }

    @Test func waitingMenuNeedsYouAndIdleReposStayCollapsed() throws {
        let row = try #require(LeadIndex.build(from: [
            make("lead", role: "lead"),
            make("idle", cwd: "/w/idle", status: "waiting"),
            make("menu", cwd: "/w/menu", status: "waiting", terminalMenuOpen: true),
        ]).row)
        #expect(row.repos == [
            LeadRepoLine(repo: "/w/menu", title: "menu", working: 0, needYou: 1),
            LeadRepoLine(repo: "/w/idle", title: "idle", working: 0, needYou: 0),
        ])
        #expect(row.collapsedRepos.map(\.title) == ["menu"])
        #expect(row.hiddenRepoCount == 1)
    }

    @Test func repoDisclosureStartsFoldedAndPreviewsFiveActiveRepos() throws {
        let sessions = [
            make("lead", role: "lead"),
            make("approval", cwd: "/w/request", status: "needs_approval"),
            make("idle", cwd: "/w/idle", status: "waiting"),
        ] + (1...6).map { make("worker-\($0)", cwd: "/w/worker-\($0)") }
        let row = try #require(LeadIndex.build(from: sessions).row)
        #expect(!LeadRepoDisclosure.initial.isExpanded)
        #expect(LeadRepoDisclosure.initial.visibleRepos(in: row).isEmpty)
        #expect(LeadRepoDisclosure.preview.visibleRepos(in: row).map(\.title) == [
            "request", "worker-1", "worker-2", "worker-3", "worker-4",
        ])
        #expect(row.hiddenRepoCount == 3)
        #expect(LeadRepoDisclosure.all.visibleRepos(in: row).suffix(3).map(\.title) == ["worker-5", "worker-6", "idle"])
        #expect(row.summary == "1 repo needs you · 6 working")
    }

    @Test func foldedRowKeepsTheClearFilterTitle() throws {
        let row = try #require(LeadIndex.build(from: [
            make("lead", role: "lead"), make("worker"),
        ]).row)

        #expect(LeadRepoDisclosure.initial.visibleRepos(in: row).isEmpty)
        #expect(row.clearFilterTitle(for: "/w/harbor") == "Showing harbor · show all")
        #expect(row.clearFilterTitle(for: nil) == nil)
    }

    @Test func summaryCountsReposWithOpenRequestsOrWorkingSessions() {
        let lead = make("lead", role: "lead")
        let idle = make("idle", status: "waiting")
        let workers = [make("worker-1"), make("worker-2")]
        let approval = make("approval", status: "needs_approval")
        let menu = make("menu", cwd: "/w/beacon", status: "waiting", terminalMenuOpen: true)

        #expect(LeadIndex.build(from: [lead, idle]).row?.summary == "All quiet")
        #expect(LeadIndex.build(from: [lead] + workers).row?.summary == "1 working")
        #expect(LeadIndex.build(from: [lead, approval]).row?.summary == "1 repo needs you")
        #expect(LeadIndex.build(from: [lead, approval, menu] + workers).row?.summary == "2 repos need you · 1 working")
    }

    @Test func sameNamedFoldersStayApart() throws {
        let row = try #require(LeadIndex.build(from: [
            make("l", role: "lead"), make("a", cwd: "/work/harbor"), make("b", cwd: "/clients/harbor"),
        ]).row)
        #expect(Set(row.repos.map(\.repo)) == ["/work/harbor", "/clients/harbor"])
        #expect(Set(row.repos.map(\.title)) == ["work/harbor", "clients/harbor"])
    }

    @Test func projectRootsWidenSubfolders() throws {
        let row = try #require(LeadIndex.build(
            from: [make("l", role: "lead"), make("a", cwd: "/w/harbor/ios"), make("b", cwd: "/w/harbor")],
            extraRoots: ["/w/harbor/"]
        ).row)
        #expect(row.repos.map(\.repo) == ["/w/harbor"])
        #expect(row.repos[0].working == 2)
    }

    @Test func newestLiveLeadWins() throws {
        let row = try #require(LeadIndex.build(from: [
            make("old", role: "lead", updated: 1_000), make("new", role: "lead", updated: 5_000),
        ]).row)
        #expect(row.session.id == "new")
    }

    @Test func filterHidesThePinnedLeadAndFoldsOtherLiveLeads() {
        let otherSessions = [
            make("helper", helperOf: "lead"),
            make("other-lead", role: "lead", updated: 1_500),
            make("other-repo", cwd: "/w/beacon"),
        ]
        let sessions = [make("lead", role: "lead")] + otherSessions
        let index = LeadIndex.build(from: sessions)
        // A second live Lead is folded into the Lead row (`earlier`), not a list row.
        #expect(index.row?.earlier.map(\.id) == ["other-lead"])
        #expect(index.filter(sessions, repo: nil).map(\.id) == ["helper", "other-repo"])
        #expect(index.filter(sessions, repo: "/w/harbor").map(\.id) == ["helper"])
        #expect(index.filter(sessions, repo: nil, includePinnedLead: true).map(\.id) == ["lead", "helper", "other-repo"])

        let finishedSessions = [make("lead", status: "done", role: "lead"), make("helper", helperOf: "lead")]
        let finishedIndex = LeadIndex.build(from: finishedSessions)
        #expect(finishedIndex.row == nil)
        #expect(finishedIndex.filter(finishedSessions, repo: nil).map(\.id) == ["lead", "helper"])
    }

    @Test func filterKeepsOneRepoAndParentsOfItsHelpers() {
        let sessions = [make("l", cwd: "/h", role: "lead"), make("a", cwd: "/w/harbor"),
                        make("b", cwd: "/w/beacon"), make("c", cwd: "/w/wt/x", ownRepo: "/w/harbor"),
                        make("p", cwd: "/w/harbor"), make("h", cwd: "/w/beacon", status: "needs_approval", helperOf: "p")]
        let index = LeadIndex.build(from: sessions)
        #expect(index.filter(sessions, repo: "/w/harbor").map(\.id) == ["a", "c", "p"])
        // Beacon's helper needs you: its parent (in harbor) stays so the helper shows.
        #expect(index.filter(sessions, repo: "/w/beacon").map(\.id) == ["b", "p", "h"])
        #expect(index.filter(sessions, repo: "/none").isEmpty)
        // Without a lead nothing is filtered.
        #expect(LeadIndex.none.filter(sessions, repo: "/w/harbor").count == 6)
    }
}
