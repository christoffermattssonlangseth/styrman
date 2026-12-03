import Foundation
import Testing
@testable import Styrman

@Suite struct OrchestrationTests {
    private func decodeServer(_ json: String) throws -> ServerMsg {
        try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8))
    }

    private func encodeClient(_ msg: ClientMsg) throws -> [String: Any] {
        let data = try JSONEncoder().encode(msg)
        return try JSONSerialization.jsonObject(with: data) as! [String: Any]
    }

    @Test func rulesServerMsgDecodesGlobalAndFolderScopes() throws {
        let json = """
        {
          "type": "rules",
          "rules": [
            {"scope": "", "text": "Be concise.", "updated_ms": 1700000000000},
            {"scope": "/Users/me/work/styrman", "text": "Run cargo test.", "updated_ms": 1700000001000}
          ]
        }
        """
        let msg = try decodeServer(json)
        guard case .rules(let rules) = msg else {
            Issue.record("expected .rules, got \(msg)")
            return
        }
        #expect(rules.count == 2)
        #expect(rules[0].isGlobal)
        #expect(rules[0].scopeName == "Everywhere")
        #expect(rules[0].text == "Be concise.")
        #expect(rules[0].updatedMs == 1700000000000)
        #expect(!rules[1].isGlobal)
        #expect(rules[1].scope == "/Users/me/work/styrman")
        #expect(rules[1].scopeName == "styrman")
    }

    @Test func tasksServerMsgDecodesAllStatesAndPaused() throws {
        let json = """
        {
          "type": "tasks",
          "paused": false,
          "tasks": [
            {
              "id": "01J00000000000000000000001",
              "folder": "/Users/me/work/styrman",
              "text": "Fix the tests",
              "state": "queued",
              "created_by": "phone:dev1",
              "created_ms": 1000,
              "position": 0
            },
            {
              "id": "01J00000000000000000000002",
              "folder": "/Users/me/work/styrman",
              "text": "Refactor parser",
              "state": "assigned",
              "assignee": "01S00000000000000000000001",
              "created_by": "mac",
              "created_ms": 2000,
              "assigned_ms": 2500,
              "position": 1
            },
            {
              "id": "01J00000000000000000000003",
              "folder": "/Users/me/work/app",
              "text": "Add lint",
              "state": "done",
              "assignee": "01S00000000000000000000001",
              "created_by": "agent:01S0",
              "created_ms": 3000,
              "assigned_ms": 3100,
              "finished_ms": 3900,
              "result": "Added clippy check and fixed 2 warnings.",
              "position": 0
            },
            {
              "id": "01J00000000000000000000004",
              "folder": "/Users/me/work/app",
              "text": "Future state",
              "state": "future_state",
              "created_by": "mac",
              "created_ms": 4000
            }
          ]
        }
        """
        let msg = try decodeServer(json)
        guard case .tasks(let tasks, let paused) = msg else {
            Issue.record("expected .tasks, got \(msg)")
            return
        }
        #expect(!paused)
        #expect(tasks.count == 4)
        #expect(tasks[0].state == .queued)
        #expect(tasks[0].assignee == nil)
        #expect(tasks[0].folderName == "styrman")
        #expect(tasks[0].position == 0)

        #expect(tasks[1].state == .assigned)
        #expect(tasks[1].assignee == "01S00000000000000000000001")
        #expect(tasks[1].assignedMs == 2500)

        #expect(tasks[2].state == .done)
        #expect(tasks[2].isFinished)
        #expect(tasks[2].finishedMs == 3900)
        #expect(tasks[2].result == "Added clippy check and fixed 2 warnings.")

        #expect(tasks[3].state == .unknown)
        #expect(tasks[3].position == 0)
    }

    @Test func sessionSummaryWorkerDefaultsToFalse() throws {
        let oldJson = #"{"id":"S1","agent":"claude","native_id":"n1","shared":true,"status":"waiting","created_ms":0,"updated_ms":0,"last_seq":0}"#
        let old = try JSONDecoder().decode(SessionSummary.self, from: Data(oldJson.utf8))
        #expect(!old.worker)

        let workerJson = #"{"id":"S2","agent":"codex","native_id":"n2","shared":true,"status":"waiting","created_ms":0,"updated_ms":0,"last_seq":0,"worker":true}"#
        let worker = try JSONDecoder().decode(SessionSummary.self, from: Data(workerJson.utf8))
        #expect(worker.worker)
    }

    @Test func clientMessagesEncodeInSnakeCase() throws {
        let getRules = try encodeClient(.getRules)
        #expect(getRules["type"] as? String == "get_rules")

        let setRule = try encodeClient(.setRule(scope: "/tmp/repo", text: "Always test."))
        #expect(setRule["type"] as? String == "set_rule")
        #expect(setRule["scope"] as? String == "/tmp/repo")
        #expect(setRule["text"] as? String == "Always test.")

        let listTasks = try encodeClient(.listTasks)
        #expect(listTasks["type"] as? String == "list_tasks")

        let addTask = try encodeClient(.addTask(folder: "/tmp/repo", text: "Fix bug"))
        #expect(addTask["type"] as? String == "add_task")
        #expect(addTask["folder"] as? String == "/tmp/repo")
        #expect(addTask["text"] as? String == "Fix bug")

        let updateText = try encodeClient(.updateTask(id: "T1", text: "New text"))
        #expect(updateText["type"] as? String == "update_task")
        #expect(updateText["id"] as? String == "T1")
        #expect(updateText["text"] as? String == "New text")
        #expect(updateText["position"] == nil)

        let updatePos = try encodeClient(.updateTask(id: "T1", position: 2))
        #expect(updatePos["type"] as? String == "update_task")
        #expect(updatePos["id"] as? String == "T1")
        #expect(updatePos["position"] as? Int == 2)
        #expect(updatePos["text"] == nil)

        let cancel = try encodeClient(.cancelTask(id: "T1"))
        #expect(cancel["type"] as? String == "cancel_task")
        #expect(cancel["id"] as? String == "T1")

        let requeue = try encodeClient(.requeueTask(id: "T1"))
        #expect(requeue["type"] as? String == "requeue_task")
        #expect(requeue["id"] as? String == "T1")

        let pause = try encodeClient(.setPipelinePaused(paused: false))
        #expect(pause["type"] as? String == "set_pipeline_paused")
        #expect(pause["paused"] as? Bool == false)

        let worker = try encodeClient(.setWorker(session: "S1", on: true))
        #expect(worker["type"] as? String == "set_worker")
        #expect(worker["session"] as? String == "S1")
        #expect(worker["on"] as? Bool == true)
    }
}
