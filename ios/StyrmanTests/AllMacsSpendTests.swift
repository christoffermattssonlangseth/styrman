import Foundation
import Testing
@testable import Styrman

@Suite struct AllMacsSpendTests {
    private func usage(_ usd: Double, unpriced: Bool = false) -> TokenUsage {
        TokenUsage(input: 1000, estimatedUsd: usd, hasUnpricedModels: unpriced)
    }

    private func repo(_ name: String, path: String, identity: String?, claude: Double = 0, codex: Double = 0,
                      sessions: [SessionCost] = []) -> RepoSpend {
        RepoSpend(name: name, path: path, identity: identity, checkouts: 1,
                  claude: claude > 0 ? usage(claude) : TokenUsage(),
                  codex: codex > 0 ? usage(codex) : TokenUsage(), sessions: sessions)
    }

    private func report(_ repos: [RepoSpend]) -> UsageReport {
        var r = UsageReport()
        r.reposToday = repos
        r.reposWeek = repos
        r.reposReported = true
        r.days = [DayUsage(date: "2026-12-11", usage: usage(1))]
        return r
    }

    private func mac(_ id: String, online: Bool = true, fresh: Bool = true, today: String? = nil,
                     _ repos: [RepoSpend]?) -> MacSpendInput {
        MacSpendInput(machineID: id, machine: id, online: online, report: repos.map(report), fresh: fresh, today: today)
    }

    @Test func decodesRepoRowsAndOldReportsWithoutThem() throws {
        let json = """
        {"days":[],"models":[],"today":[],"week":[],
         "repos_today":[{"name":"tool","path":"/r/tool","identity":"github.com/a/tool","checkouts":2,
           "claude":{"tokens":{"input":5,"output":0,"cache_read":0,"cache_write":0},"estimated_usd":2.5},
           "codex":{"tokens":{"input":1,"output":0,"cache_read":0,"cache_write":0},"estimated_usd":0.5},
           "other":{"tokens":{"input":0,"output":0,"cache_read":0,"cache_write":0}},
           "sessions":[{"session":"s1","agent":"claude","usage":{"tokens":{"input":5,"output":0,"cache_read":0,"cache_write":0},"estimated_usd":2.5}},{"bad":1}]}]}
        """
        let r = try JSONDecoder().decode(UsageReport.self, from: Data(json.utf8))
        #expect(r.reposToday.count == 1)
        #expect(r.reposToday[0].checkouts == 2)
        #expect(r.reposToday[0].claude.estimatedUsd == 2.5)
        #expect(r.reposToday[0].sessions.count == 1)
        #expect(r.reposWeek.isEmpty)
        let old = try JSONDecoder().decode(UsageReport.self, from: Data(#"{"days":[],"models":[],"today":[],"week":[]}"#.utf8))
        #expect(old.reposToday.isEmpty)
    }

    @Test func sameRemoteCombinesAcrossMacs() {
        let a = mac("studio", [repo("tool", path: "/a/tool", identity: "github.com/a/tool", claude: 2, codex: 1)])
        let b = mac("remote", [repo("tool", path: "/b/tool", identity: "github.com/a/tool", claude: 3)])
        let s = AllMacsSpend([a, b], period: .today)
        #expect(s.repos.count == 1)
        #expect(s.repos[0].combined)
        #expect(s.repos[0].machines == ["studio", "remote"])
        #expect(s.repos[0].claude.estimatedUsd == 5)
        #expect(s.repos[0].codex.estimatedUsd == 1)
        #expect(s.totalUsd == 6)
        #expect(!s.partial)
    }

    @Test func equalNamesWithoutAVerifiedMatchStayApart() {
        let a = mac("studio", [repo("app", path: "/a/app", identity: nil, claude: 2)])
        let b = mac("remote", [repo("app", path: "/b/app", identity: nil, claude: 3),
                               repo("app", path: "/c/app", identity: "github.com/x/app", claude: 1)])
        let s = AllMacsSpend([a, b], period: .week)
        #expect(s.repos.count == 3)
        #expect(s.repos.map(\.name) == ["app", "app", "app"])
        #expect(s.repos.map(\.totalUsd) == [3, 2, 1])
        #expect(s.repos.allSatisfy { !$0.combined })
    }

    @Test func offlineAndOldMacsMakeTheTotalsPartial() {
        let ok = mac("studio", [repo("tool", path: "/a/tool", identity: "x/y", claude: 2)])
        let none = mac("remote", nil)
        let off = mac("laptop", online: false, [repo("tool", path: "/l/tool", identity: "x/y", claude: 1)])
        var oldReport = UsageReport()
        oldReport.days = [DayUsage(date: "2026-12-11", usage: usage(4))]
        #expect(!oldReport.reposReported)
        let old = MacSpendInput(machineID: "old", machine: "old", online: true, report: oldReport)
        let s = AllMacsSpend([ok, none, off, old], period: .today)
        #expect(s.partial)
        #expect(s.gaps.count == 3)
        #expect(s.gaps.contains { $0.hasPrefix("laptop") })
        #expect(s.gaps.contains { $0.hasPrefix("remote") })
        #expect(s.gaps.contains { $0.hasPrefix("old") })
        #expect(s.totalUsd == 3)
    }

    @Test func unpricedUsageMarksTheTotalPartial() {
        var r = repo("tool", path: "/a/tool", identity: "x/y", claude: 2)
        r.claude.hasUnpricedModels = true
        let s = AllMacsSpend([mac("studio", [r])], period: .today)
        #expect(s.partial && s.gaps.isEmpty)
    }

    @Test func costliestSessionsComeFirstAcrossMacs() throws {
        func session(_ id: String, _ usd: Double) throws -> SessionCost {
            let json = #"{"session":"\#(id)","agent":"claude","usage":{"tokens":{"input":1,"output":0,"cache_read":0,"cache_write":0},"estimated_usd":\#(usd)}}"#
            return try JSONDecoder().decode(SessionCost.self, from: Data(json.utf8))
        }
        let a = mac("studio", [repo("t", path: "/a", identity: "x/y", claude: 3, sessions: [try session("s1", 1), try session("s2", 2)])])
        let b = mac("remote", [repo("t", path: "/b", identity: "x/y", claude: 5, sessions: [try session("s3", 5)])])
        let s = AllMacsSpend([a, b], period: .today)
        #expect(s.repos[0].sessions.map(\.cost.session) == ["s3", "s2", "s1"])
        #expect(s.repos[0].sessions[0].machine == "remote")
    }

    @Test func freshestQuotaIsShownOncePerPlan() throws {
        func provider(_ at: Int64) throws -> UsageProvider {
            let json = #"{"id":"claude","estimated":false,"observed_at_ms":\#(at),"windows":[]}"#
            return try JSONDecoder().decode(UsageProvider.self, from: Data(json.utf8))
        }
        let q = AllMacsSpend.freshestQuota([("studio", [try provider(100)]), ("remote", [try provider(300)])])
        #expect(q.count == 1)
        #expect(q[0].machine == "remote")
    }

    @Test func aMacWithNoUsageIsNotMistakenForAnOldOne() {
        var r = UsageReport()
        r.reposReported = true
        r.days = [DayUsage(date: "2026-12-11", usage: TokenUsage())]
        let s = AllMacsSpend([MacSpendInput(machineID: "a", machine: "a", online: true, report: r)], period: .today)
        #expect(s.gaps.isEmpty && s.repos.isEmpty)
        // Spend only from 8-14 days ago leaves the 7-day rows empty but is not an old Mac either.
        r.days = [DayUsage(date: "2026-12-01", usage: usage(5)), DayUsage(date: "2026-12-11", usage: TokenUsage())]
        let t = AllMacsSpend([MacSpendInput(machineID: "a", machine: "a", online: true, report: r)], period: .week)
        #expect(t.gaps.isEmpty)
    }

    @Test func aReportFromAnotherDayIsNotShownAsTodays() {
        let r = [repo("tool", path: "/a/tool", identity: "x/y", claude: 2)]
        let stale = AllMacsSpend([mac("studio", today: "2026-12-12", r)], period: .today)
        #expect(stale.repos.isEmpty)
        #expect(stale.partial && stale.gaps[0].hasPrefix("studio"))
        let current = AllMacsSpend([mac("studio", today: "2026-12-11", r)], period: .today)
        #expect(current.repos.count == 1 && !current.partial)
    }

    @Test func aReconnectedMacStaysPartialUntilItsNewReportArrives() {
        let r = [repo("tool", path: "/a/tool", identity: "x/y", claude: 2)]
        let waiting = AllMacsSpend([mac("studio", fresh: false, today: "2026-12-11", r)], period: .today)
        #expect(waiting.partial)
        #expect(waiting.gaps == ["studio: refreshing"])
        let arrived = AllMacsSpend([mac("studio", fresh: true, today: "2026-12-11", r)], period: .today)
        #expect(!arrived.partial)
    }

    @Test func separateAccountsOnTwoMacsAreNotMergedIntoOneQuota() throws {
        func provider(_ at: Int64, reset: Int64, plan: String = "Max") throws -> UsageProvider {
            let json = #"{"id":"claude","estimated":false,"observed_at_ms":\#(at),"plan_name":"\#(plan)","windows":[{"title":"Week","used_fraction":0.5,"resets_at_ms":\#(reset),"rolling":false}]}"#
            return try JSONDecoder().decode(UsageProvider.self, from: Data(json.utf8))
        }
        // Same plan and reset time: one account, the freshest reading once.
        let same = AllMacsSpend.freshestQuota([("studio", [try provider(100, reset: 9)]), ("remote", [try provider(300, reset: 9)])])
        #expect(same.count == 1 && same[0].machine == "remote")
        // Different reset times (or plans): different accounts, each shown with its Mac.
        let apart = AllMacsSpend.freshestQuota([("studio", [try provider(100, reset: 9)]), ("remote", [try provider(300, reset: 10)])])
        #expect(apart.count == 2)
        let plans = AllMacsSpend.freshestQuota([("studio", [try provider(100, reset: 9)]), ("remote", [try provider(300, reset: 9, plan: "Pro")])])
        #expect(plans.count == 2)
    }

    @Test func todayTextIsThePhonesDate() {
        let tz = TimeZone(identifier: "Asia/Tokyo")!
        let now = Date(timeIntervalSince1970: 1_797_000_000) // 2026-12-11 14:40 UTC, 23:40 in Tokyo
        #expect(AllMacsSpendSections.todayText(now, timeZone: tz) == "2026-12-11")
        #expect(AllMacsSpendSections.todayText(now.addingTimeInterval(1_200), timeZone: tz) == "2026-12-12")
    }
}
