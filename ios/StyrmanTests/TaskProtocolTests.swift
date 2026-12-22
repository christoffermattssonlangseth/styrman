import Foundation
import Testing
@testable import Styrman

/// Tasks for people: the JSON examples from docs/card-deck.md, answer values per
/// type, queue order, form validation, claim rules and the 404 fallback.
@Suite("TaskProtocol")
struct TaskProtocolTests {
    @Test func taskPushUsesRequestAndMachine() throws {
        let task = try #require(Machines.RequestedTask(
            category: "TASK", payload: ["request": "t1", "machine": "mac-2"]
        ))
        #expect(task.id == "t1")
        #expect(task.machine == "mac-2")
    }

    @Test func taskPushCanUseExplicitTaskField() throws {
        let task = try #require(Machines.RequestedTask(
            category: "", payload: ["task": "t1", "machine": ""]
        ))
        #expect(task.id == "t1")
        #expect(task.machine == nil)
    }

    @Test func taskPushLeavesOtherPayloadsToExistingRoutes() {
        #expect(Machines.RequestedTask(category: "TASK", payload: ["session": "s1"]) == nil)
        #expect(Machines.RequestedTask(category: "TASK", payload: ["request": ""]) == nil)
        #expect(Machines.RequestedTask(category: "DECK", payload: ["request": "d1"]) == nil)
    }

    @Test func taskActionsRouteToOpenOrClaim() throws {
        let payload: [AnyHashable: Any] = ["request": "t1", "machine": "mac-2"]
        for category in ["TASK", "TASK_DUE"] {
            let open = try #require(Machines.RequestedTask(category: category, payload: payload, action: "TASK_OPEN"))
            #expect(open.id == "t1" && open.machine == "mac-2" && !open.claim)
            let claim = try #require(Machines.RequestedTask(category: category, payload: payload, action: "TASK_CLAIM"))
            #expect(claim.id == "t1" && claim.machine == "mac-2" && claim.claim)
            // A tap on the body behaves like Open.
            let tap = try #require(Machines.RequestedTask(
                category: category, payload: payload, action: "com.apple.UNNotificationDefaultActionIdentifier"))
            #expect(!tap.claim)
        }
        #expect(Machines.RequestedTask(category: "TASK_DUE", payload: [:], action: "TASK_CLAIM") == nil)
        #expect(Machines.RequestedTask(category: "DECK", payload: ["request": "d1"], action: "TASK_CLAIM") == nil)
    }

    @Test func deckPushWithTaskKeyIsNotATaskPush() {
        #expect(Machines.RequestedTask(category: "DECK", payload: ["task": "t1", "request": "d1"]) == nil)
    }

    @Test func lookupOnlyTreats404AsGone() {
        #expect(TaskLookupPolicy.result(for: QuickAnswer.Failure.status(404, "x")) == .notFound)
        #expect(TaskLookupPolicy.result(for: QuickAnswer.Failure.status(503, "x")) == .failed)
        #expect(TaskLookupPolicy.result(for: URLError(.timedOut)) == .failed)
    }

    @Test func lookupDecisions() {
        typealias P = TaskLookupPolicy
        #expect(P.decide([.found(open: true), .failed], offline: true, machineNamed: false) == .open)
        #expect(P.decide([.found(open: false)], offline: false, machineNamed: false) == .inbox)
        #expect(P.decide([.failed], offline: false, machineNamed: true) == .wait)
        #expect(P.decide([.notFound], offline: false, machineNamed: false) == .inbox)
        #expect(P.decide([.notFound], offline: true, machineNamed: false) == .wait)
        #expect(P.decide([.notFound], offline: true, machineNamed: true) == .inbox)
        #expect(P.decide([], offline: true, machineNamed: true) == .wait)
        #expect(P.decide([], offline: false, machineNamed: false) == .inbox)
    }

    private func decode<T: Decodable>(_ type: T.Type, _ json: String) throws -> T {
        try TasksJSON.decoder.decode(type, from: Data(json.utf8))
    }

    /// The encoded JSON, parsed back for a key-order-free comparison.
    private func object(_ value: some Encodable) throws -> NSDictionary {
        let data = try TasksJSON.encoder.encode(value)
        return try #require(JSONSerialization.jsonObject(with: data) as? NSDictionary)
    }

    private func json(_ value: JSONValue) throws -> Any {
        try JSONSerialization.jsonObject(with: TasksJSON.encoder.encode(value), options: [.fragmentsAllowed])
    }

    private func summary(_ id: String, due: Int64? = nil, created: Int64, state: DeckState = .open) -> TaskSummary {
        TaskSummary(id: id, title: id, source: "Test", kind: .pick, dueMs: due, createdMs: created, state: state, total: 1)
    }

    // MARK: Decoding

    @Test func decodesTasksChangedWithAndWithoutIds() throws {
        func server(_ json: String) throws -> ServerMsg {
            try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8))
        }
        guard case .tasksChanged(let none) = try server(#"{"type":"tasks_changed"}"#) else {
            Issue.record("expected .tasksChanged"); return
        }
        #expect(none.isEmpty)
        guard case .tasksChanged(let ids) = try server(#"{"type":"tasks_changed","ids":["a","b"]}"#) else {
            Issue.record("expected .tasksChanged"); return
        }
        #expect(ids == ["a", "b"])
    }

    @Test func decodesSummaryFromSpec() throws {
        let list = try decode(TaskList.self, """
        {"tasks":[{
          "id":"01M9TASK","title":"Batch 12","source":"Pictor","type":"pick",
          "route":{"kind":"team","id":"workspace-id"},"due_ms":1796976000000,
          "created_ms":1796900000000,"state":"open","answered":1,"total":2,
          "claim":null,"labels":null
        }]}
        """)
        let t = try #require(list.tasks.first)
        #expect(t.id == "01M9TASK")
        #expect(t.title == "Batch 12")
        #expect(t.source == "Pictor")
        #expect(t.kind == .pick)
        #expect(t.route == .team("workspace-id"))
        #expect(t.dueMs == 1_796_976_000_000)
        #expect(t.createdMs == 1_796_900_000_000)
        #expect(t.state == .open)
        #expect(t.answered == 1 && t.total == 2 && t.remaining == 1)
        #expect(t.claim == nil)
        #expect(t.labels == nil)
        #expect(t.detailLine == "Pictor · Pick · 1/2")
    }

    @Test func decodesRoutesAndASwipeWithLabelsAndAClaim() throws {
        let me = try decode(TaskSummary.self, """
        {"id":"d1","title":"Deck","source":"Styrman","type":"swipe","route":{"kind":"me"},"due_ms":null,
         "created_ms":5,"state":"done","answered":3,"total":3,
         "claim":{"item_kind":"deck","item_id":"d1","claimed_by":"p-1","claimed_by_name":"Pat Doe","claimed_ms":9,
                  "notes":[{"id":"n1","author_id":"p-1","author_name":"Pat Doe","text":"on it","created_ms":10}]},
         "labels":{"right":"real","left":"false","up":"skip"}}
        """)
        #expect(me.route == .me)
        #expect(me.dueMs == nil)
        #expect(me.state == .done)
        #expect(me.labels == DeckLabels(right: "real", left: "false", up: "skip"))
        let claim = try #require(me.claim)
        #expect(claim.itemKind == .deck)
        #expect(claim.claimedBy == "p-1")
        #expect(claim.claimedByName == "Pat Doe")
        #expect(claim.handedBy == nil)
        #expect(claim.notes.first?.text == "on it")
        #expect(me.claimKind == .deck)

        let person = try decode(TaskSummary.self, """
        {"id":"t2","title":"T","source":"S","type":"form","route":{"kind":"person","id":"p-2"},
         "created_ms":1,"state":"open","answered":0,"total":1,
         "claim":{"item_kind":"task","item_id":"t2","claimed_by":"p-2","claimed_by_name":"Sam","claimed_ms":3,
                  "handed_by":"p-1","handed_by_name":"Pat"}}
        """)
        #expect(person.route == .person("p-2"))
        #expect(person.claim?.itemKind == .task)
        #expect(person.claim?.handedByName == "Pat")
        #expect(person.claim?.notes.isEmpty == true)
    }

    @Test func unknownTypesStateAndBrokenRowsStillList() throws {
        let list = try decode(TaskList.self, """
        {"tasks":[
          {"id":"new","title":"Draw on it","source":"Pictor","type":"markup","route":{"kind":"crew","id":"x"},
           "created_ms":1,"state":"paused","answered":0,"total":4,"claim":null,"labels":null,"extra":{"a":1}},
          {"title":"no id"},
          {"id":"ok","title":"Fine","source":"S","type":"compare","route":{"kind":"me"},"created_ms":2,
           "state":"open","answered":0,"total":1}
        ]}
        """)
        #expect(list.tasks.map(\.id) == ["new", "ok"])
        let new = list.tasks[0]
        #expect(new.kind == .unknown("markup"))
        #expect(!new.kind.isKnown)
        #expect(new.route == .unknown("crew"))
        // A state this app doesn't know is read-only, not a failure.
        #expect(!new.isOpen)
    }

    @Test func decodesPickDetailFromSpec() throws {
        let d = try decode(TaskDetail.self, """
        {"id":"t","title":"Colors","source":"Pictor","type":"pick","route":{"kind":"me"},"due_ms":null,
         "created_ms":1,"state":"open","answered":1,"total":2,"claim":null,"labels":null,
         "items":[
           {"id":"color","type":"pick","prompt":"Which?","multiple":false,
            "options":[{"id":"a","text":"A","image":null},{"id":"b","text":null,"image":"b.png"}]},
           {"id":"many","type":"pick","prompt":"Which rendering?","multiple":true,
            "options":[{"id":"blue","text":"Blue","image":"blue.png"},{"id":"red","text":"Red"}]}
         ],
         "answers":{"color":"b"}}
        """)
        #expect(d.summary.kind == .pick)
        #expect(d.items.count == 2)
        guard case let .pick(options, multiple) = d.items[0].content else {
            Issue.record("not a pick"); return
        }
        #expect(!multiple)
        #expect(options == [TaskOption(id: "a", text: "A"), TaskOption(id: "b", image: "b.png")])
        #expect(!options[0].hasImage && options[1].hasImage)
        guard case let .pick(_, many) = d.items[1].content else { Issue.record("not a pick"); return }
        #expect(many)
        #expect(d.items[0].displayPrompt == "Which?")
        #expect(d.answers == ["color": .string("b")])
        #expect(d.firstUnansweredIndex == 1)
        #expect(TaskController.slots(d.items[0]) == [1])
        #expect(TaskController.slots(d.items[1]) == [0])
    }

    @Test func decodesCompareFormApproveAndSwipeItems() throws {
        let d = try decode(TaskDetail.self, """
        {"id":"t","title":"Mixed","source":"S","type":"form","route":{"kind":"me"},"created_ms":1,
         "state":"open","answered":2,"total":5,
         "items":[
           {"id":"pair","type":"compare","prompt":"Which looks better?","a":{"image":"a.png","text":"A"},"b":{"image":"b.png","text":"B"}},
           {"id":"survey","type":"form","fields":[
              {"id":"note","label":"Notes","type":"text"},
              {"id":"count","label":"Count","type":"number","required":true},
              {"id":"quality","label":"Quality","type":"choice","options":["good","poor"],"required":true},
              {"id":"retry","label":"Try again?","type":"yes_no"},
              {"id":"sketch","label":"Sketch","type":"drawing"}]},
           {"id":"report","type":"approve","prompt":"Sign off report","file":"docs/report.pdf"},
           {"id":"result","type":"approve","result":{"id":"result-id","version":2}},
           {"id":"s-0001","type":"swipe","image":"crops/1.png","context":"ctx/1.png","channel":"At488","sample":"Biochain D"}
         ],
         "answers":{"pair":"same","survey":{"count":3,"quality":"good","retry":false},"report":null}}
        """)
        #expect(d.items.count == 5)
        guard case let .compare(a, b) = d.items[0].content else { Issue.record("compare"); return }
        #expect(a == TaskOption(id: "", text: "A", image: "a.png"))
        #expect(b.displayText == "B")
        #expect(TaskController.slots(d.items[0]) == [0, 1])

        guard case let .form(fields) = d.items[1].content else { Issue.record("form"); return }
        #expect(fields.map(\.kind) == [.text, .number, .choice(["good", "poor"]), .yesNo, .unknown("drawing")])
        #expect(fields.map(\.required) == [false, true, true, false, false])

        #expect(d.items[2].content == .approve(file: "docs/report.pdf", result: nil))
        #expect(d.items[3].content == .approve(file: nil, result: TaskResultRef(id: "result-id", version: 2)))
        #expect(d.items[4].content == .swipe(image: "crops/1.png", context: "ctx/1.png", channel: "At488", sample: "Biochain D"))

        // Null answers are not answers.
        #expect(d.answers.keys.sorted() == ["pair", "survey"])
        #expect(TaskAnswerValue.compareChoice(d.answers["pair"]) == .same)
        let draft = TaskFormDraft(fields: fields, answer: d.answers["survey"])
        #expect(draft.text["count"] == "3")
        #expect(draft.choice["quality"] == "good")
        #expect(draft.yesNo["retry"] == false)
        #expect(d.firstUnansweredIndex == 2)
    }

    @Test func unknownItemKeepsItsIndex() throws {
        let d = try decode(TaskDetail.self, """
        {"id":"t","title":"T","source":"S","type":"pick","route":{"kind":"me"},"created_ms":1,"state":"open",
         "answered":0,"total":3,
         "items":[{"id":"x","type":"markup","shapes":[1]},
                  {"id":"y","type":"pick","options":"not a list"},
                  {"id":"z","type":"pick","options":[{"id":"o","image":"o.png"}]}],
         "answers":{}}
        """)
        #expect(d.items.map(\.id) == ["x", "y", "z"])
        #expect(d.items[0].content == .unknown("markup"))
        #expect(d.items[1].content == .unknown("pick"))
        #expect(d.items[2].isKnown)
        #expect(TaskController.slots(d.items[2]) == [0])
    }

    @Test func swipeTaskOpensAsADeck() throws {
        let d = try decode(TaskDetail.self, """
        {"id":"s","title":"Spots","source":"Pictor","type":"swipe","route":{"kind":"me"},"created_ms":7,
         "state":"open","answered":1,"total":2,"labels":{"right":"real","left":"false"},
         "items":[{"id":"s-1","type":"swipe","image":"1.png","context":"c1.png","channel":"At488","sample":"D"},
                  {"id":"s-2","type":"swipe","prompt":"Look closely","image":"2.png"}],
         "answers":{"s-1":"real"}}
        """)
        let deck = d.asDeckDetail
        #expect(deck.id == "s")
        #expect(deck.labels == DeckLabels(right: "real", left: "false", up: nil))
        #expect(deck.items.map(\.n) == [0, 1])
        #expect(deck.items[0].caption == "At488 · D")
        #expect(deck.items[0].hasContext)
        #expect(deck.items[0].label == "real")
        #expect(deck.items[1].caption == "Look closely")
        #expect(!deck.items[1].hasContext)
        #expect(deck.firstUnansweredIndex == 1)
    }

    @Test func morningBriefListsTasks() throws {
        let brief = try JSONDecoder().decode(MorningBrief.self, from: Data("""
        {"since_ms":1,"until_ms":2,"worked":[],"waiting":[],"broke":[],
         "tasks":[{"id":"t","title":"Batch","source":"Pictor","type":"approve","route":{"kind":"me"},
                   "due_ms":3,"created_ms":1,"state":"open","answered":0,"total":1,"claim":null,"labels":null}]}
        """.utf8))
        #expect(brief.tasks.map(\.id) == ["t"])
        #expect(brief.tasks.first?.kind == .approve)
        let old = try JSONDecoder().decode(MorningBrief.self, from: Data(#"{"since_ms":1,"until_ms":2}"#.utf8))
        #expect(old.tasks.isEmpty)
        #expect(old.isEmpty)
        #expect(!brief.isEmpty)
    }

    // MARK: Answers

    @Test func encodesPickAnswers() throws {
        #expect(try object(TaskAnswerRequest(id: "color", answer: try #require(TaskAnswerValue.pick(["blue", "red"], multiple: true))))
                == ["id": "color", "answer": ["blue", "red"]] as NSDictionary)
        #expect(TaskAnswerValue.pick(["blue", "blue", "red"], multiple: true) == .array([.string("blue"), .string("red")]))
        #expect(TaskAnswerValue.pick([], multiple: true) == nil)
        #expect(try object(TaskAnswerRequest(id: "color", answer: try #require(TaskAnswerValue.pick(["b"], multiple: false))))
                == ["id": "color", "answer": "b"] as NSDictionary)
        #expect(TaskAnswerValue.pickedIds(.array([.string("a"), .string("b")])) == ["a", "b"])
        #expect(TaskAnswerValue.pickedIds(.string("a")) == ["a"])
        #expect(TaskAnswerValue.pickedIds(nil).isEmpty)
    }

    @Test func encodesCompareAnswers() throws {
        for (choice, raw) in [(TaskAnswerValue.CompareChoice.a, "a"), (.b, "b"), (.same, "same")] {
            #expect(try object(TaskAnswerRequest(id: "pair", answer: TaskAnswerValue.compare(choice)))
                    == ["id": "pair", "answer": raw] as NSDictionary)
        }
    }

    @Test func encodesFormAnswerFromSpec() throws {
        let fields = [
            TaskField(id: "note", label: "Notes", kind: .text),
            TaskField(id: "count", label: "Count", required: true, kind: .number),
            TaskField(id: "quality", label: "Quality", required: true, kind: .choice(["good", "poor"])),
            TaskField(id: "retry", label: "Try again?", kind: .yesNo),
        ]
        var draft = TaskFormDraft()
        draft.text["count"] = " 3 "
        draft.choice["quality"] = "good"
        draft.yesNo["retry"] = false
        let outcome = TaskFormValidator.validate(fields, draft)
        #expect(outcome.errors.isEmpty)
        let answer = try #require(outcome.answer)
        // Optional empty text is left out; the number is a JSON number.
        #expect(try object(TaskAnswerRequest(id: "survey", answer: answer))
                == ["id": "survey", "answer": ["count": 3, "quality": "good", "retry": false]] as NSDictionary)
        let encoded = try #require(String(data: TasksJSON.encoder.encode(answer), encoding: .utf8))
        #expect(encoded.contains(#""count":3"#))
    }

    @Test func formValidationBlocksAndExplains() {
        let fields = [
            TaskField(id: "name", label: "Name", required: true, kind: .text),
            TaskField(id: "n", label: "N", kind: .number),
            TaskField(id: "q", label: "Q", required: true, kind: .choice(["x"])),
            TaskField(id: "ok", label: "OK?", required: true, kind: .yesNo),
        ]
        var draft = TaskFormDraft()
        draft.text["name"] = "   "
        draft.text["n"] = "twelve"
        let bad = TaskFormValidator.validate(fields, draft)
        #expect(bad.answer == nil)
        #expect(bad.errors == ["name": "Required", "n": "Enter a number", "q": "Required", "ok": "Required"])

        draft.text["name"] = "Pat"
        draft.text["n"] = "2,5"
        draft.choice["q"] = "x"
        draft.yesNo["ok"] = true
        let good = TaskFormValidator.validate(fields, draft)
        #expect(good.errors.isEmpty)
        #expect(good.answer == .object(["name": .string("Pat"), "n": .number(2.5), "q": .string("x"), "ok": .bool(true)]))

        draft.choice["q"] = "not listed"
        #expect(TaskFormValidator.validate(fields, draft).errors["q"] == "Pick one of the options")
    }

    @Test func encodesApproveAnswers() throws {
        let approve = try #require(TaskAnswerValue.approve(.approve, comment: "  "))
        #expect(try object(TaskAnswerRequest(id: "report", answer: approve))
                == ["id": "report", "answer": ["decision": "approve"]] as NSDictionary)
        let withComment = try #require(TaskAnswerValue.approve(.approve, comment: "Nice"))
        #expect(withComment == .object(["decision": .string("approve"), "comment": .string("Nice")]))
        // Request changes needs a comment.
        #expect(TaskAnswerValue.approve(.requestChanges, comment: " ") == nil)
        let earlier = TaskAnswerValue.approve(.requestChanges, comment: "Fix the title")
        let prefill = TaskAnswerValue.commentPrefill(earlier)
        #expect(prefill == "Fix the title")
        #expect(TaskAnswerValue.approveComment(prefill, prefill: prefill) == "")
        #expect(TaskAnswerValue.approveComment("Looks good", prefill: prefill) == "Looks good")
        #expect(TaskAnswerValue.commentPrefill(TaskAnswerValue.approve(.approve, comment: "Nice")) == "")
        let changes = try #require(TaskAnswerValue.approve(.requestChanges, comment: " Fix the legend "))
        #expect(try object(TaskAnswerRequest(id: "report", answer: changes))
                == ["id": "report", "answer": ["decision": "request_changes", "comment": "Fix the legend"]] as NSDictionary)
        let back = try #require(TaskAnswerValue.decision(changes))
        #expect(back.0 == .requestChanges && back.1 == "Fix the legend")
    }

    @Test func encodesSwipeAnswersAndUndo() throws {
        #expect(try object(TaskAnswerRequest(id: "s-0001", answer: TaskAnswerValue.swipe("yes")))
                == ["id": "s-0001", "answer": "yes"] as NSDictionary)
        // The deck screen's undo ("unset") is null in the task API.
        #expect(TaskAnswerValue.swipe("unset") == .null)
        #expect(try object(TaskAnswerRequest(id: "s-0001", answer: .null))
                == ["id": "s-0001", "answer": NSNull()] as NSDictionary)
    }

    @Test func handoffBodyLeavesOutAnEmptyNote() throws {
        #expect(try object(TaskHandoffRequest(toPersonId: "p-2", note: nil)) == ["to_person_id": "p-2"] as NSDictionary)
        #expect(try object(TaskHandoffRequest(toPersonId: "p-2", note: "over to you"))
                == ["to_person_id": "p-2", "note": "over to you"] as NSDictionary)
    }

    // MARK: Order, due, support

    @Test func queueOrderIsOverdueThenDueThenNewest() {
        let now: Int64 = 1_000_000
        let tasks = [
            summary("undated-old", created: 10),
            summary("due-later", due: now + 7_200_000, created: 1),
            summary("closed-new", due: now - 10, created: 900, state: .done),
            summary("overdue-a-little", due: now - 60_000, created: 5),
            summary("undated-new", created: 50),
            summary("due-soon", due: now + 60_000, created: 2),
            summary("overdue-a-lot", due: now - 3_600_000, created: 3),
            summary("closed-old", created: 100, state: .expired),
        ]
        #expect(TaskOrdering.sorted(tasks, nowMs: now).map(\.id) == [
            "overdue-a-lot", "overdue-a-little", "due-soon", "due-later",
            "undated-new", "undated-old", "closed-new", "closed-old",
        ])
        #expect(summary("x", due: now - 1, created: 0).isOverdue(nowMs: now))
        #expect(!summary("x", due: now - 1, created: 0, state: .done).isOverdue(nowMs: now))
        #expect(!summary("x", created: 0).isOverdue(nowMs: now))
    }

    @Test func dueText() {
        let now: Int64 = 10_000_000_000
        #expect(TaskDue.text(dueMs: now + 25 * 60_000, nowMs: now) == "Due in 25 min")
        #expect(TaskDue.text(dueMs: now + 3 * 3_600_000, nowMs: now) == "Due in 3 h")
        #expect(TaskDue.text(dueMs: now + 50 * 3_600_000, nowMs: now) == "Due in 2 days")
        #expect(TaskDue.text(dueMs: now - 4 * 3_600_000, nowMs: now) == "Overdue by 4 h")
        #expect(TaskDue.text(dueMs: now - 1_000, nowMs: now) == "Overdue by 1 min")
    }

    @Test func taskQueueSupportFallsBackOn404Only() {
        #expect(TasksSupport.after(status: 200, was: nil) == true)
        #expect(TasksSupport.after(status: 404, was: nil) == false)
        #expect(TasksSupport.after(status: 404, was: true) == false)
        // A failure that says nothing about support keeps what we knew.
        #expect(TasksSupport.after(status: 500, was: true) == true)
        #expect(TasksSupport.after(status: 0, was: nil) == nil)
        #expect(TasksSupport.after(status: 401, was: false) == false)
    }

    // MARK: Claims

    private func claimed(by person: String, name: String) -> InboxClaim {
        InboxClaim(itemKind: .task, itemId: "t", claimedBy: person, claimedByName: name, claimedMs: 1,
                   handedBy: nil, handedByName: nil, notes: [])
    }

    @Test func claimActionsFollowTeamModeAndOwnership() {
        var t = TaskSummary(id: "t", title: "T", source: "S", kind: .form, route: .team("w"), createdMs: 1, total: 1)
        // Personal mode: nothing.
        #expect(TaskClaimActions.of(t, teamMode: false, canClaim: true, canReassign: true, myPersonId: "me") == TaskClaimActions())
        // Unclaimed: a member claims; only approvers/owners hand off unclaimed work.
        #expect(TaskClaimActions.of(t, teamMode: true, canClaim: true, canReassign: false, myPersonId: "me")
                == TaskClaimActions(claim: true))
        #expect(TaskClaimActions.of(t, teamMode: true, canClaim: true, canReassign: true, myPersonId: "me")
                == TaskClaimActions(claim: true, handOff: true))
        // A viewer can't do anything.
        #expect(!TaskClaimActions.of(t, teamMode: true, canClaim: false, canReassign: false, myPersonId: "me").any)
        // Mine: release and hand off.
        t.claim = claimed(by: "me", name: "Me")
        #expect(TaskClaimActions.of(t, teamMode: true, canClaim: true, canReassign: false, myPersonId: "me")
                == TaskClaimActions(release: true, handOff: true, claimedByMe: true))
        // Someone else's: only who has it.
        t.claim = claimed(by: "p-2", name: "Sam")
        let other = TaskClaimActions.of(t, teamMode: true, canClaim: true, canReassign: true, myPersonId: "me")
        #expect(!other.any)
        #expect(other.claimedByOther == "Sam")
        // Closed: nothing to claim.
        t.claim = nil
        t.state = .done
        #expect(!TaskClaimActions.of(t, teamMode: true, canClaim: true, canReassign: true, myPersonId: "me").any)
    }

    // MARK: Screen state

    @MainActor
    @Test func controllerRecordsProgressAndAdvancesToTheNextUnanswered() {
        let items = (0..<3).map { TaskItem(id: "i\($0)", content: .compare(a: TaskOption(id: "", text: "A"), b: TaskOption(id: "", text: "B"))) }
        let detail = TaskDetail(
            summary: TaskSummary(id: "t", title: "T", source: "S", kind: .compare, createdMs: 1, answered: 1, total: 3),
            items: items, answers: ["i1": .string("a")]
        )
        let c = TaskController(fixture: detail)
        #expect(c.index == 0)
        #expect(!c.showingDone)
        c.record("i0", .string("b"), progress: DeckAnswerResponse(answered: 2, total: 3, state: .open))
        c.advance()
        #expect(c.index == 2)
        #expect(c.answeredCount == 2)
        #expect(c.detail?.summary.answered == 2)
        c.record("i2", .string("same"), progress: DeckAnswerResponse(answered: 3, total: 3, state: .done))
        c.advance()
        #expect(c.showingDone)
        #expect(c.detail?.summary.state == .done)
        c.goThroughAgain()
        #expect(!c.showingDone && c.index == 0)
        // Undo removes the answer.
        c.record("i0", .null, progress: DeckAnswerResponse(answered: 2, total: 3, state: .open))
        #expect(c.answer(for: items[0]) == nil)
    }

    @MainActor
    @Test func finishedTaskOpensOnTheDoneState() {
        let items = [TaskItem(id: "only", content: .approve(file: "a.pdf", result: nil))]
        let detail = TaskDetail(
            summary: TaskSummary(id: "t", title: "T", source: "S", kind: .approve, createdMs: 1, state: .done, answered: 1, total: 1),
            items: items, answers: ["only": .object(["decision": .string("approve")])]
        )
        let c = TaskController(fixture: detail)
        #expect(c.showingDone)
        #expect(c.index == 0)
        #expect(!c.isOpen)
    }

    @Test func sharingFieldsDecodeAndOlderDaemonsLeaveThemOut() throws {
        let new = try JSONDecoder().decode(TaskSummary.self, from: Data("""
        {"id":"d","title":"Spots","source":"Pictor","type":"swipe","route":"me","state":"open",
         "answered":0,"total":3,"created_ms":1,"shareable":true,"shared":false}
        """.utf8))
        #expect(new.shareable == true)
        #expect(new.shared == false)
        let old = try JSONDecoder().decode(TaskSummary.self, from: Data("""
        {"id":"d","title":"Spots","source":"Pictor","type":"swipe","route":"me","state":"open",
         "answered":0,"total":3,"created_ms":1}
        """.utf8))
        #expect(old.shareable == nil)
        #expect(old.shared == nil)
    }

    // MARK: Return for revision

    @Test func returnFieldsDecodeAndOlderDaemonsLeaveThemOut() throws {
        let base = #""id":"t","title":"T","source":"S","type":"compare","route":{"kind":"me"},"answered":0,"total":1,"created_ms":1"#
        let old = try decode(TaskSummary.self, "{\(base),\"state\":\"open\"}")
        #expect(!old.canReturn && old.returned == nil && old.successor == nil && old.revisedLine == nil)

        let open = try decode(TaskSummary.self, """
        {\(base),"state":"open","returnable":true,"revises":{"id":"t0","reason":"Include the baseline"}}
        """)
        #expect(open.canReturn)
        #expect(open.revises?.id == "t0")
        #expect(open.revisedLine == "Revised: Include the baseline")

        let returned = try decode(TaskSummary.self, """
        {\(base),"state":"cancelled","returned":{"reason":"Add a scale bar","by":"Pat","at_ms":5},"successor":"t2"}
        """)
        #expect(!returned.canReturn && !returned.isOpen)
        #expect(returned.returned == TaskReturn(reason: "Add a scale bar", by: "Pat", atMs: 5))
        #expect(returned.successor == "t2")
        #expect(TaskSummaryRow.stateText(returned) == "Returned")
        #expect(TaskSummaryRow.stateText(summary("c", created: 1, state: .cancelled)) == "Cancelled")
    }

    @Test func returnReasonIsTrimmedRequiredAndLimited() throws {
        #expect(TaskReturn.sendable("  Add a scale bar\n") == "Add a scale bar")
        #expect(TaskReturn.sendable(" \n ") == nil)
        #expect(TaskReturn.sendable(String(repeating: "x", count: 500)) != nil)
        #expect(TaskReturn.sendable(String(repeating: "x", count: 501)) == nil)
        #expect(try object(TaskReturnRequest(reason: "Redo")) == ["reason": "Redo"])
    }

    @MainActor
    @Test func returningATaskLocksItAndKeepsItsItems() {
        var open = TaskSummary(id: "t", title: "T", source: "S", kind: .compare, createdMs: 1, total: 1)
        open.returnable = true
        let c = TaskController(fixture: TaskDetail(summary: open, items: [
            TaskItem(id: "x", content: .compare(a: TaskOption(id: "", text: "A"), b: TaskOption(id: "", text: "B"))),
        ]))
        #expect(c.isOpen && c.detail?.summary.canReturn == true)
        var closed = open
        closed.state = .cancelled
        closed.returnable = nil
        closed.returned = TaskReturn(reason: "Redo", by: "Pat", atMs: 2)
        c.setReturned(closed)
        #expect(!c.isOpen && !c.showingDone)
        #expect(c.items.count == 1)
        #expect(c.detail?.summary.returned?.reason == "Redo")
    }

}
