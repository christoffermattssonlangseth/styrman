import Foundation
import Testing
@testable import Styrman

private func event(_ seq: UInt64, ms: Int64, source: String = "daemon", _ kind: String) throws -> Event {
    let json = #"{"session":"S","seq":\#(seq),"at_ms":\#(ms),"source":"\#(source)","kind":\#(kind)}"#
    return try JSONDecoder().decode(Event.self, from: Data(json.utf8))
}

@Suite @MainActor struct ChecksTests {
    /// "Checking…" under the reply, replaced in place by the result.
    @Test func aRunShowsOnceAndEndsInPlace() throws {
        let t = SessionTimeline(sessionId: "S")
        t.apply([
            try event(1, ms: 1_000, source: "hook", #"{"type":"assistant_message","message":"m1","text":"Done.","mode":"final"}"#),
            try event(2, ms: 1_100, #"{"type":"checks","run":"r1","state":"running","summary":"Checking…","started_ms":1100,"inferred":true}"#),
        ])
        guard case .checks(let id, let running) = t.items[1] else { Issue.record("no checks row: \(t.items)"); return }
        #expect(running.isRunning && running.headline == "Checking…")
        t.apply([try event(3, ms: 39_000, #"{"type":"checks","run":"r1","state":"failed","summary":"3 failing","passed":211,"failed":3,"started_ms":1100,"duration_ms":38000,"inferred":true}"#)])
        #expect(t.items.count == 2)
        guard case .checks(let id2, let done) = t.items[1] else { Issue.record("row gone"); return }
        #expect(id2 == id)
        #expect(done.isBad && done.failed == 3 && done.took == "38s")
        #expect(done.headline == "Claims done, tests fail: 3 failing")
        // A new run is a new row.
        t.apply([try event(4, ms: 50_000, #"{"type":"checks","run":"r2","state":"passed","summary":"214 tests pass","started_ms":50000,"duration_ms":125000,"inferred":false}"#)])
        guard case .checks(_, let pass) = t.items[2] else { Issue.record("no second row"); return }
        #expect(pass.headline == "Checked: 214 tests pass" && pass.took == "2m 05s")
    }

    @Test func theSummaryAndTheOutputDecode() throws {
        let summary = #"{"id":"S","agent":"claude","native_id":"n","shared":true,"status":"waiting","created_ms":1,"updated_ms":2,"last_seq":3,"checks":{"run":"r","state":"timed_out","summary":"tests ran past 10 min","started_ms":5}}"#
        let s = try JSONDecoder().decode(SessionSummary.self, from: Data(summary.utf8))
        #expect(s.checks?.isBad == true && s.checks?.inferred == nil)
        let run = #"{"run":"r","state":"passed","summary":"checks pass","started_ms":5,"inferred":false,"session":"S","root":"/r","commands":[{"name":"tests","run":"cargo test"}],"output":"ok","truncated":true}"#
        let r = try JSONDecoder().decode(ChecksRun.self, from: Data(run.utf8))
        #expect(r.brief.isPassed && r.commands.first?.run == "cargo test" && r.output == "ok" && r.truncated)
        #expect(r.freshness == nil)

        let states: [(ChecksRun.Freshness, String)] = [
            (.matches, "Checkout matches"),
            (.changed, "Checkout has changed since this check"),
            (.unknown, "State unknown"),
        ]
        for (state, label) in states {
            let json = run.dropLast() + #","freshness":"\#(state.rawValue)"}"#
            let detail = try JSONDecoder().decode(ChecksRun.self, from: Data(json.utf8))
            #expect(detail.freshness == state && detail.freshness?.label == label)
        }
    }

    /// A rehearsal's run carries what was combined; older daemons send none.
    @Test func aRehearsalDecodes() throws {
        let plain = #"{"run":"r","state":"passed","summary":"checks pass","started_ms":5,"inferred":false,"root":"/r","commands":[],"output":"","truncated":false}"#
        let plainRun = try JSONDecoder().decode(ChecksRun.self, from: Data(plain.utf8))
        #expect(plainRun.rehearsal == nil && !plainRun.brief.isRehearsal)
        let json = #"{"run":"r","state":"failed","summary":"Rehearsal on main: two conflicts (a.rs)","started_ms":5,"inferred":false,"rehearsed":true,"root":"/r/.git/styrman-rehearsals","commands":[{"name":"tests","run":"cargo test"}],"output":"Rehearsal: 2 items onto main","truncated":false,"freshness":"changed","rehearsal":{"repo":"/r","base":{"name":"main","commit":"aaa"},"items":[{"name":"one","commit":"bbb"},{"name":"two","commit":"ccc"}],"merged":1,"conflict":{"item":"two","files":["a.rs"]},"not_run":["tests"],"confined":"sandbox-exec","expired":"one moved (bbb → ddd)","log":"/d/r.log","later":1}}"#
        let run = try JSONDecoder().decode(ChecksRun.self, from: Data(json.utf8))
        let r = try #require(run.rehearsal)
        #expect(r.base.name == "main" && r.items.map(\.name) == ["one", "two"] && r.merged == 1)
        #expect(r.conflict?.item == "two" && r.conflict?.files == ["a.rs"] && r.conflict?.message == nil)
        #expect(r.notRun == ["tests"] && r.confined == "sandbox-exec")
        #expect(r.expired == "one moved (bbb → ddd)" && run.freshness == .changed)
        // The row knows before the run loads: no "Run again" for a rehearsal.
        #expect(run.brief.isRehearsal)
        let row = #"{"run":"r","state":"failed","summary":"s","started_ms":5,"rehearsed":true}"#
        #expect(try JSONDecoder().decode(ChecksBrief.self, from: Data(row.utf8)).isRehearsal)
    }
}
