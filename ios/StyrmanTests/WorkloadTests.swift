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
