import Foundation
import Testing
@testable import Styrman

@Suite struct PushLevelsTests {
    private func plan(_ json: String) throws -> PushPlan {
        guard case .pushPlan(let plan) = try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8)) else {
            throw CocoaError(.coderInvalidValue)
        }
        return plan
    }

    private func wire(_ msg: ClientMsg) throws -> [String: JSONValue] {
        try JSONDecoder().decode([String: JSONValue].self, from: JSONEncoder().encode(msg))
    }

    @Test func planDecodesAndUnknownLevelsAreNow() throws {
        let empty = try plan(#"{"type":"push_plan"}"#)
        #expect(AlertKind.allCases.allSatisfy { empty.level($0) == .now })
        #expect(empty.times.isEmpty && !empty.usesRoundUp)
        #expect(empty.bundleEnd(at: .distantPast) == nil)

        let full = try plan(#"{"type":"push_plan","levels":{"finished":"round_up","jobs":"weekly","brief":"never","later":"never"},"times":["12:00"],"bundle_until_ms":60000}"#)
        #expect(full.level(.finished) == .roundUp)
        #expect(full.level(.jobs) == .now)
        #expect(full.level(.brief) == .never)
        #expect(full.usesRoundUp)
        #expect(full.bundleEnd(at: Date(timeIntervalSince1970: 59)) == Date(timeIntervalSince1970: 60))
        #expect(full.bundleEnd(at: Date(timeIntervalSince1970: 60)) == nil, "it ends on the clock, without a message")
    }

    @Test func messagesEncode() throws {
        #expect(try wire(.getPushPlan) == ["type": .string("get_push_plan")])
        #expect(try wire(.bundleFinishes(minutes: 30)) == ["type": .string("bundle_finishes"), "minutes": .number(30)])
        let set = try JSONSerialization.jsonObject(with: JSONEncoder().encode(
            ClientMsg.setPushLevels(levels: ["finished": .roundUp], times: ["12:00"]))) as? NSDictionary
        #expect(set == ["type": "set_push_levels", "levels": ["finished": "round_up"], "times": ["12:00"]] as NSDictionary)
    }

    @Test func theFirstRoundUpGetsTimesAndNowIsLeftOut() {
        var plan = PushPlan()
        plan.set(.finished, to: .never)
        #expect(plan.times.isEmpty)
        plan.set(.jobs, to: .roundUp)
        #expect(plan.times == PushPlan.suggestedTimes)
        plan.times = ["08:00"]
        plan.set(.tasks, to: .roundUp)
        #expect(plan.times == ["08:00"], "your own times stay")
        plan.set(.finished, to: .now)
        #expect(plan.levels == ["jobs": .roundUp, "tasks": .roundUp])
        #expect(!AlertKind.failures.levels.contains(.roundUp), "errors don't wait")
    }

    @Test func timesReadAndAdd() {
        #expect(PushPlan.minutes("07:05") == 425)
        #expect(PushPlan.minutes("24:00") == nil)
        #expect(PushPlan.minutes("noon") == nil)
        #expect(PushPlan.time(425) == "07:05")
        #expect(PushPlan().nextFreeTime == "12:00")
        #expect(PushPlan(times: ["12:00", "23:30"]).nextFreeTime == "00:30")
        #expect(PushPlan(times: ["13:00", "12:00"]).nextFreeTime == "14:00")
    }

    /// The Mac's answer is what's shown; without one there is no plan to edit.
    @MainActor @Test func theConnectionShowsWhatTheMacConfirms() {
        let mac = LevelsTestDaemon()
        let connection = DaemonConnection(local: mac)
        connection.bundleFinishes(minutes: 30)
        #expect(connection.pushPlan == nil)
        #expect(mac.asked.isEmpty, "a Mac without levels isn't asked")

        connection.receiveLocal(.pushPlan(PushPlan(levels: ["jobs": .never])))
        #expect(connection.pushPlan?.level(.jobs) == .never)
        connection.bundleFinishes(minutes: 30)
        #expect(mac.asked == [30])
        #expect(connection.pushPlan?.bundleUntilMs == nil, "not bundling until the Mac says so")
    }
}

@MainActor
private final class LevelsTestDaemon: LocalDaemon {
    let host = "Test"
    var asked: [Int] = []

    func start(on connection: DaemonConnection) {
        connection.receiveLocal(.hello(protocolVersion: 1, daemonVersion: "test", deviceId: "device",
                                       host: host, warnings: [], usageSupported: false, lan: nil))
    }

    func send(_ message: ClientMsg, on connection: DaemonConnection) -> Bool {
        if case .bundleFinishes(let minutes) = message { asked.append(minutes) }
        return true
    }

    func request(_ path: String, query: [URLQueryItem], method: String, body: Data?,
                 on connection: DaemonConnection) throws -> (Data, Int) {
        (Data(), 404)
    }
}
