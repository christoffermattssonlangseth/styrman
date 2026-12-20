import Foundation
import Testing
@testable import Styrman

@Suite("LeadRow")
struct LeadRowTests {
    private func make(
        _ id: String, cwd: String = "/w/harbor", status: String = "working", role: String? = nil,
        helperOf: String? = nil, updated: Int64 = 2_000, ownRepo: String? = nil
    ) -> SessionSummary {
        var obj: [String: Any] = [
            "id": id, "agent": "claude", "native_id": "n-\(id)", "cwd": cwd, "shared": true,
            "status": status, "created_ms": 1_000, "updated_ms": updated, "last_seq": 1,
        ]
        if let role { obj["role"] = role }
        if let helperOf { obj["helper_of"] = helperOf }
        if let ownRepo { obj["own_branch_repo"] = ownRepo }
        return try! JSONDecoder().decode(SessionSummary.self, from: JSONSerialization.data(withJSONObject: obj))
    }

    @Test func noLeadMeansNoRow() {
        #expect(LeadRow.build(from: []) == nil)
        #expect(LeadRow.build(from: [make("a"), make("b", status: "waiting")]) == nil)
        // A finished lead is not pinned.
        #expect(LeadRow.build(from: [make("l", status: "done", role: "lead"), make("a")]) == nil)
    }

    @Test func roleDecodesAndIsOptional() {
        #expect(make("l", role: "lead").role == "lead")
        #expect(make("a").role == nil)
    }

    @Test func countsPerRepo() throws {
        let sessions = [
            make("l", cwd: "/home/me", role: "lead"),
            make("a", cwd: "/w/harbor", status: "working"),
            make("b", cwd: "/w/harbor", status: "needs_approval"),
            make("c", cwd: "/w/harbor", status: "waiting", helperOf: "a"),
            make("d", cwd: "/w/beacon", status: "working"),
            make("e", cwd: "/w/beacon", status: "working"),
            make("f", cwd: "/w/beacon", status: "done"),
            // A worktree counts for its repo.
            make("g", cwd: "/w/wt/harbor-fix", status: "working", ownRepo: "/w/harbor"),
        ]
        let row = try #require(LeadRow.build(from: sessions))
        #expect(row.session.id == "l")
        // Harbor needs you, so it comes first.
        #expect(row.repos == [
            LeadRepoLine(repo: "harbor", working: 2, needYou: 2),
            LeadRepoLine(repo: "beacon", working: 2, needYou: 0),
        ])
        #expect(row.repos[0].detail == "2 working · 2 need you")
        #expect(LeadRepoLine(repo: "x", working: 0, needYou: 1).detail == "1 needs you")
        #expect(LeadRepoLine(repo: "x", working: 0, needYou: 0).detail == "quiet")
    }

    @Test func newestLiveLeadWins() throws {
        let row = try #require(LeadRow.build(from: [
            make("old", role: "lead", updated: 1_000), make("new", role: "lead", updated: 5_000),
        ]))
        #expect(row.session.id == "new")
    }

    @Test func filterKeepsOneRepo() {
        let sessions = [make("a", cwd: "/w/harbor"), make("b", cwd: "/w/beacon"),
                        make("c", cwd: "/w/wt/x", ownRepo: "/w/harbor")]
        #expect(LeadRow.filter(sessions, repo: nil).count == 3)
        #expect(LeadRow.filter(sessions, repo: "harbor").map(\.id) == ["a", "c"])
        #expect(LeadRow.filter(sessions, repo: "none").isEmpty)
    }
}
