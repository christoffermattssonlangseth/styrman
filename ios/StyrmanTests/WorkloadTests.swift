import Foundation
import Testing
@testable import Styrman

@MainActor
struct WorkloadTests {
    private let hello = #"{"type":"hello","protocol":1,"daemon_version":"0.1.0","device_id":"test","host":"Mac"}"#
    private let queue = """
        {"type":"workload","items":[
          {"id":"checks","kind":"checks","label":"Harbor","queued_at":1000,"started_at":2000,"state":"running"},
          {"id":"job","kind":"job","label":"Index","queued_at":3000,"state":"held"},
          {"id":"night","kind":"night","label":"Compare","session":"s1","queued_at":4000,"state":"waiting"}
        ],"paused":true,"auto_hold":"Disk low","other_heavy":3,"build_bytes":38000000000}
        """

    @Test func wireShapeAndOrder() throws {
        let decoder = JSONDecoder()
        let old = try decoder.decode(ServerMsg.self, from: Data(hello.utf8))
        guard case .hello(_, _, _, _, _, _, _, _, _, _, _, _, _, _, let supported, _) = old,
              case .workload(let snapshot) = try decoder.decode(ServerMsg.self, from: Data(queue.utf8)) else {
            Issue.record("Expected hello and workload")
            return
        }
        #expect(!supported)
        #expect(snapshot.running.map(\.id) == ["checks"])
        #expect(snapshot.waiting.map(\.id) == ["job", "night"])
        #expect(snapshot.running.first?.timeOrigin == Date(timeIntervalSince1970: 2))
        #expect(snapshot.waiting.first?.timeOrigin == Date(timeIntervalSince1970: 3))
        #expect(snapshot.waiting.last?.session == "s1")
        #expect(snapshot.paused)
        #expect(snapshot.autoHold == "Disk low")
        #expect(snapshot.otherHeavy == 3)
        #expect(snapshot.buildBytes == 38_000_000_000)
        let commands: [(ClientMsg, [String: String])] = [
            (.workloadSubscribe, ["type": "workload_subscribe"]),
            (.workloadUnsubscribe, ["type": "workload_unsubscribe"]),
            (.workloadMoveFirst(id: "job"), ["type": "workload_move_first", "id": "job"]),
            (.workloadCancel(id: "night"), ["type": "workload_cancel", "id": "night"]),
            (.workloadStop(id: "run"), ["type": "workload_stop", "id": "run"]),
            (.workloadKeepWaiting(id: "run"), ["type": "workload_keep_waiting", "id": "run"])
        ]
        for (command, expected) in commands {
            let frame = try JSONEncoder().encode(command)
            #expect(try JSONDecoder().decode([String: String].self, from: frame) == expected)
        }
        let pause = try JSONEncoder().encode(ClientMsg.workloadPause(paused: false))
        let fields = try #require(JSONSerialization.jsonObject(with: pause) as? [String: Any])
        #expect(fields["type"] as? String == "workload_pause")
        #expect(fields["paused"] as? Bool == false)
    }

    @Test func quietHoursAreAdditiveAndRunNowHasItsWireName() throws {
        let old = #"{"type":"workload","items":[],"paused":false,"other_heavy":0}"#
        let quiet = #"""
        {"type":"workload","items":[
          {"id":"a","kind":"checks","label":"Harbor","queued_at":1,"state":"held"}
        ],"paused":false,"auto_hold":"Quiet hours until 08:00","other_heavy":0,"quiet_until":"08:00","quiet_held":3}
        """#
        guard case .workload(let before) = try JSONDecoder().decode(ServerMsg.self, from: Data(old.utf8)),
              case .workload(let during) = try JSONDecoder().decode(ServerMsg.self, from: Data(quiet.utf8)) else {
            Issue.record("Expected workload")
            return
        }
        #expect(before.quietUntil == nil)
        #expect(before.quietHeldText == nil)
        #expect(during.quietUntil == "08:00")
        #expect(during.quietHeldText == "3 held for quiet hours")
        let frame = try JSONEncoder().encode(ClientMsg.workloadRunNow(id: "a"))
        #expect(try JSONDecoder().decode([String: String].self, from: frame) == ["type": "workload_run_now", "id": "a"])
    }

    @Test func stuckRunsDecodeAndOldOnesDecodeWithout() throws {
        let json = """
        {"items": [
          {"id": "a", "kind": "checks", "label": "Repo", "queued_at": 1, "started_at": 2,
           "state": "running", "stuck_ms": 1500000},
          {"id": "b", "kind": "checks", "label": "Repo", "queued_at": 1, "started_at": 2,
           "state": "running"},
          {"id": "c", "kind": "job", "label": "Job", "queued_at": 1, "state": "waiting"}
        ], "paused": false, "other_heavy": 0}
        """
        let snapshot = try JSONDecoder().decode(WorkloadSnapshot.self, from: Data(json.utf8))
        #expect(snapshot.items.map(\.looksStuck) == [true, false, false])
        #expect(snapshot.items.first?.stuckMs == 1_500_000)
    }

    @Test func turnItemsCarryTheirCommandAndOldOnesDecodeWithout() throws {
        let json = #"""
        {"type":"workload","items":[
          {"id":"t","kind":"checks","label":"cargo test","queued_at":1,"state":"waiting","command":"cargo test -p styrd"},
          {"id":"c","kind":"checks","label":"Harbor","queued_at":1,"state":"running"}
        ],"paused":false,"other_heavy":0}
        """#
        guard case .workload(let snapshot) = try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8)) else {
            Issue.record("Expected workload")
            return
        }
        #expect(snapshot.items.first?.command == "cargo test -p styrd")
        #expect(snapshot.items.last?.command == nil)
    }

    private let strained = """
        {"type":"machine","machine":{"level":"critical","summary":"swap 22 GB, disk 6 GB free","since_ms":5,
         "holding":true,"load":400.5,"cores":10,"swap_bytes":22000000000,"free_bytes":6000000000,
         "sessions":145,"idle_sessions":120,
         "idle_helpers":[{"session":"s1","name":"fixer","idle_since_ms":1},{"session":"s2","name":"reviewer","idle_since_ms":2}],
         "simulators":[{"udid":"u1","name":"iPhone 17"},{"udid":"u2","name":"iPad","in_use":true}],
         "build_folders":[{"path":"/private/tmp/x-target","bytes":9000000000}],
         "log":[{"at_ms":5,"text":"Mac critical"}]}}
        """

    private func health(_ json: String) throws -> MachineHealth {
        guard case .machine(let health) = try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8)) else {
            throw CocoaError(.coderInvalidValue)
        }
        return health
    }

    @Test func machineHealthDecodesWithItsCauses() throws {
        let bad = try health(strained)
        #expect(bad.level == .critical)
        #expect(bad.holding)
        #expect(bad.title == "Mac critically strained")
        #expect(bad.numbers == "Load 401, swap 22.0 GB, disk 6.0 GB free")
        #expect(bad.idleHelpers.map(\.session) == ["s1", "s2"])
        #expect(bad.idleSimulators.map(\.udid) == ["u1"])
        #expect(bad.buildFolders.first?.bytes == 9_000_000_000)
        #expect(bad.log.first?.text == "Mac critical")

        // The least a Mac sends, and a level this app doesn't know yet.
        let fine = try health(#"{"type":"machine","machine":{"level":"ok"}}"#)
        #expect(fine.level == .ok)
        #expect(!fine.holding && fine.idleHelpers.isEmpty && fine.numbers.isEmpty)
        #expect(try health(#"{"type":"machine","machine":{"level":"on_fire"}}"#).level == .strained)
    }

    @Test func machineActionsAreOfferedOnlyWhileCritical() throws {
        for (level, offered) in [("ok", 0), ("strained", 0), ("critical", 1)] {
            let health = try health("""
            {"type":"machine","machine":{"level":"\(level)",
             "idle_helpers":[{"session":"s1","name":"fix","idle_since_ms":1}],
             "simulators":[{"udid":"u1","name":"iPhone 17"},{"udid":"u2","name":"iPad","in_use":true}]}}
            """)
            #expect(health.idleHelpers.count == 1)
            #expect(health.offeredHelpers.count == offered)
            #expect(health.offeredSimulators.count == offered)
        }
    }

    @Test func machineActionsNameWhatTheOwnerConfirmed() throws {
        func fields(_ message: ClientMsg) throws -> [String: Any] {
            try #require(JSONSerialization.jsonObject(with: JSONEncoder().encode(message)) as? [String: Any])
        }
        let end = try fields(.machineEndIdleHelpers(sessions: ["s1", "s2"]))
        #expect(end["type"] as? String == "machine_end_idle_helpers")
        #expect(end["sessions"] as? [String] == ["s1", "s2"])
        let down = try fields(.machineShutdownSimulators(simulators: ["u1"]))
        #expect(down["type"] as? String == "machine_shutdown_simulators")
        #expect(down["simulators"] as? [String] == ["u1"])
        #expect(MachineHealth.listed(["a", "b"]) == "a, b")
        #expect(MachineHealth.listed(["a", "b", "c"], limit: 2) == "a, b and 1 more")
    }

    @Test func machineStrainShowsWithoutWorkloadOpenAndActionsAnswerOnce() throws {
        let peer = WorkloadTestPeer()
        let connection = DaemonConnection(local: peer)
        func receive(_ json: String) throws {
            connection.receiveLocal(try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8)))
        }
        let supportedHello = hello.dropLast() + #","workload_supported":true}"#
        try receive(String(supportedHello))
        #expect(!connection.machine.critical)
        #expect(connection.machine.health == nil)

        // The banner needs no subscription.
        try receive(strained)
        #expect(connection.machine.critical)
        #expect(!connection.workload.isOpen)

        connection.sendMachineAction(.machineEndIdleHelpers(sessions: ["s1"]))
        connection.sendMachineAction(.machineEndIdleHelpers(sessions: ["s1"]))
        #expect(peer.messages.filter { $0 == "machine_end_idle_helpers" }.count == 1)
        #expect(connection.machine.pending)
        try receive(#"{"type":"machine_done","ok":true,"message":"Ended 1 idle helper."}"#)
        #expect(!connection.machine.pending)
        #expect(connection.machine.outcome == "Ended 1 idle helper.")

        // A refusal ends the wait too.
        connection.sendMachineAction(.machineShutdownSimulators(simulators: ["u1"]))
        try receive(#"{"type":"error","id":"workload","message":"Not allowed: only an owner."}"#)
        #expect(!connection.machine.pending)

        try receive(#"{"type":"machine","machine":{"level":"strained","holding":true}}"#)
        #expect(!connection.machine.critical)
        #expect(connection.machine.health?.holding == true)
        // A Mac that is fine says nothing after hello.
        try receive(strained)
        try receive(String(supportedHello))
        #expect(!connection.machine.critical)
        #expect(connection.machine.health == nil)
    }

    @Test func connectionSubscribesWhileOpenAndAfterReconnect() throws {
        let peer = WorkloadTestPeer()
        let connection = DaemonConnection(local: peer)
        let supportedHello = hello.dropLast() + #","workload_supported":true}"#
        let greeting = try JSONDecoder().decode(ServerMsg.self, from: Data(supportedHello.utf8))
        let snapshot = try JSONDecoder().decode(ServerMsg.self, from: Data(queue.utf8))
        // Other per-connection requests (e.g. the hand-off default) aren't part of this.
        var workloadMessages: [String] { peer.messages.filter { $0.hasPrefix("workload") } }
        connection.receiveLocal(greeting)
        #expect(connection.workloadSupported)
        #expect(workloadMessages.isEmpty)

        connection.openWorkload()
        connection.openWorkload()
        #expect(workloadMessages == ["workload_subscribe"])
        connection.receiveLocal(snapshot)
        #expect(connection.workload.snapshot?.waiting.first?.id == "job")
        connection.sendWorkloadAction(.workloadMoveFirst(id: "night"))
        #expect(workloadMessages.last == "workload_move_first")

        connection.receiveLocal(greeting)
        #expect(connection.workload.snapshot == nil)
        #expect(workloadMessages.last == "workload_subscribe")
        connection.closeWorkload()
        #expect(workloadMessages.last == "workload_subscribe")
        connection.closeWorkload()
        #expect(workloadMessages.last == "workload_unsubscribe")
        connection.receiveLocal(snapshot)
        #expect(connection.workload.snapshot == nil)
    }
}

@MainActor
private final class WorkloadTestPeer: LocalDaemon {
    let host = "Mac"
    var messages: [String] = []

    func start(on connection: DaemonConnection) {}

    func request(_ path: String, query: [URLQueryItem], method: String, body: Data?,
                 on connection: DaemonConnection) throws -> (Data, Int) {
        (Data(), 404)
    }

    func send(_ message: ClientMsg, on connection: DaemonConnection) -> Bool {
        guard let data = try? JSONEncoder().encode(message),
              let fields = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
              let type = fields["type"] as? String else { return false }
        messages.append(type)
        return true
    }
}
