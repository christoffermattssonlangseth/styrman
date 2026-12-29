// JSON samples here are the exact shapes pinned by crates/styr-core/tests/wire_shape.rs
// and crates/styr-core/src/phone.rs: if one side changes, both test suites must.

import Foundation
import Testing
@testable import Styrman
import SwiftUI

private func decode<T: Decodable>(_ type: T.Type, _ json: String) throws -> T {
    try JSONDecoder().decode(T.self, from: Data(json.utf8))
}

private func event(_ seq: UInt64, _ kind: String) -> String {
    #"{"session":"S","seq":\#(seq),"at_ms":1764000000000,"source":"hook","kind":\#(kind)}"#
}

@Suite struct ProtocolTests {
    @MainActor @Test func daemonHealthReplacesAndClearsTheMachineBanner() throws {
        let connection = DaemonConnection(local: RecallTestDaemon())
        let over = try decode(ServerMsg.self, #"{"type":"daemon_health","warnings":["open files 9/10"]}"#)
        connection.receiveLocal(over)
        #expect(connection.daemonHealthWarnings == ["open files 9/10"])
        connection.receiveLocal(try decode(ServerMsg.self, #"{"type":"daemon_health","warnings":[]}"#))
        #expect(connection.daemonHealthWarnings.isEmpty)
        connection.receiveLocal(over)
        connection.receiveLocal(.hello(protocolVersion: 1, daemonVersion: "old", deviceId: "device",
                                       host: "Test", warnings: [], usageSupported: false, lan: nil))
        #expect(connection.daemonHealthWarnings.isEmpty)
    }

    @Test func decodesCatchUpWithTotalsAndRequestDetails() throws {
        let frame = """
        {
          "type": "catch_up",
          "since_ms": 1000,
          "until_ms": 121000,
          "items": {
            "answered": [{"session":"S1","request":"R1","title":"Run tests","decision":"Allowed","by":"Terminal"}],
            "expired": [{"session":"S2","request":"R2","title":"Edit files","reason":"Timed out"}],
            "waiting": [{"session":"S3","title":"Pick a branch","since_ms":110000,"question":true,"terminal":true}]
          },
          "counts": {"answered":22,"expired":1,"waiting":1}
        }
        """
        guard case .catchUp(let summary) = try decode(ServerMsg.self, frame) else {
            Issue.record("Expected catch-up")
            return
        }
        #expect(summary.sinceMs == 1000)
        #expect(summary.untilMs == 121000)
        #expect(summary.inboxSections.map(\.title) == ["22 answered elsewhere", "1 expired", "1 agent waiting on you"])
        #expect(summary.inboxSections.map { $0.rows.count } == [1, 1, 1])
        #expect(summary.inboxSections.flatMap(\.rows).map(\.session) == ["S1", "S2", "S3"])
        #expect(summary.items.answered.first?.decision == "Allowed")
        #expect(summary.items.answered.first?.by == "Terminal")
        #expect(summary.items.expired.first?.reason == "Timed out")
        #expect(summary.items.waiting.first?.sinceMs == 110000)
        #expect(summary.items.waiting.first?.question == true)
        #expect(summary.inboxSections.last?.rows.first?.detail == "Waiting in the terminal")

        let limitedFrame = frame.replacingOccurrences(of: #""type": "catch_up","#,
                                                       with: #""type": "catch_up", "history_limited": true,"#)
        guard case .catchUp(let limited) = try decode(ServerMsg.self, limitedFrame) else {
            Issue.record("Expected catch-up with lower bounds")
            return
        }
        #expect(limited.inboxSections.map(\.title) == ["22+ answered elsewhere", "1+ expired", "1 agent waiting on you"])
    }

    @Test func notifyRepliesIsAdditive() throws {
        let off = #"{"id":"S","agent":"claude","native_id":"n","shared":true,"status":"waiting","created_ms":0,"updated_ms":0,"last_seq":0}"#
        let on = #"{"id":"S","agent":"claude","native_id":"n","shared":true,"status":"waiting","created_ms":0,"updated_ms":0,"last_seq":0,"notify_replies":true}"#
        #expect(try decode(SessionSummary.self, off).notifyReplies == false)
        #expect(try decode(SessionSummary.self, on).notifyReplies)

        let hello = try decode(ServerMsg.self, #"{"type":"hello","protocol":1,"daemon_version":"0.1.0","device_id":"D","host":"mac","notify_replies_supported":true}"#)
        guard case .hello(_, _, _, _, _, _, _, _, _, _, _, let supported, _, _, _, _) = hello else {
            Issue.record("Expected hello")
            return
        }
        #expect(supported)

        let encoded = try JSONEncoder().encode(ClientMsg.setNotifyReplies(session: "S", on: false))
        let wire = try JSONDecoder().decode([String: JSONValue].self, from: encoded)
        #expect(wire == ["type": .string("set_notify_replies"), "session": .string("S"), "on": .bool(false)])
    }

    @Test func finishedTurnBannerIsSuppressedOnlyForTheConversationOnScreen() {
        #expect(AppDelegate.suppressForegroundNotification(category: "TURN", originalCategory: nil, isShowingSession: true))
        #expect(AppDelegate.suppressForegroundNotification(category: "TURN_REPLY", originalCategory: "TURN", isShowingSession: true))
        #expect(AppDelegate.suppressForegroundNotification(category: "TURN_STEPS_123", originalCategory: "TURN", isShowingSession: true))
        #expect(!AppDelegate.suppressForegroundNotification(category: "TURN", originalCategory: nil, isShowingSession: false))
        #expect(!AppDelegate.suppressForegroundNotification(category: "TURN_FAILED", originalCategory: nil, isShowingSession: true))
        #expect(!AppDelegate.suppressForegroundNotification(category: "TURN_REPLY", originalCategory: "TURN_FAILED", isShowingSession: true))
        #expect(!AppDelegate.suppressForegroundNotification(category: "PERMISSION", originalCategory: nil, isShowingSession: true))
        #expect(AppDelegate.suppressForegroundNotification(category: "CHECKS", originalCategory: nil, isShowingSession: true))
        #expect(!AppDelegate.suppressForegroundNotification(category: "CHECKS", originalCategory: nil, isShowingSession: false))
    }

    @Test func checkoutActivityDecodesAndFormatsTheWarning() throws {
        let legacy = #"{"id":"idle","agent":"claude","native_id":"n","shared":true,"status":"waiting","created_ms":0,"updated_ms":0,"last_seq":0}"#
        #expect(try decode(SessionSummary.self, legacy).checkoutActivity == nil)
        let wire = #"""
        {"type":"session_updated","session":{"id":"idle","agent":"claude","native_id":"n","shared":true,
         "status":"waiting","created_ms":0,"updated_ms":0,"last_seq":0,
         "checkout_activity":{"cwd":"/repo/src","peers":[{"id":"01ABC12345678","agent":"codex","name":"Refactor"}]}}}
        """#
        guard case .sessionUpdated(let session) = try decode(ServerMsg.self, wire),
              let activity = session.checkoutActivity else {
            Issue.record("Expected checkout activity")
            return
        }
        #expect(activity.cwd == "/repo/src")
        #expect(activity.peers.first?.id == "01ABC12345678")
        #expect(CheckoutWarning.message(for: activity.peers) == "Refactor is working in this checkout")

        let preview = #"{"type":"checkout_peers","id":"preview","peers":[{"id":"01ABC12345678","agent":"codex"}]}"#
        guard case .checkoutPeers(let id, let peers) = try decode(ServerMsg.self, preview) else {
            Issue.record("Expected a launch preview")
            return
        }
        #expect(id == "preview")
        #expect(CheckoutWarning.message(for: peers) == "Codex 12345678 is working in this checkout")
        #expect(CheckoutWarning.message(for: peers + activity.peers) == "2 sessions are working in this checkout")
        #expect(CheckoutWarning.message(for: []) == nil)
    }

    @Test func expiredHumanTaskStateDecodes() throws {
        #expect(try decode(DeckState.self, #""expired""#) == .expired)
    }

    @Test func escalationLadderIsAdditive() throws {
        let old = #"{"id":"S","agent":"claude","native_id":"n","shared":true,"status":"waiting","created_ms":0,"updated_ms":0,"last_seq":0}"#
        #expect(try decode(SessionSummary.self, old).ladder == nil)
        let current = #"""
        {"id":"S2","agent":"claude","native_id":"n2","shared":true,"status":"waiting","created_ms":0,"updated_ms":0,"last_seq":0,
        "ladder":{"stuck_minutes":15,"steps":[
          {"session":"S1","agent":"claude","choice":{"size":"small","model":"haiku","effort":"low","why":"routed"},"reason":"routed start","outcome":"checks failed",
           "token_usage":{"tokens":{"input":100,"output":20,"cache_read":0,"cache_write":0},"estimated_usd":0.001}},
          {"session":"S2","agent":"claude","choice":{"size":"medium","model":"sonnet","effort":"medium","why":"retry"},"reason":"checks failed"}
        ]}}
        """#
        let summary = try decode(SessionSummary.self, current)
        #expect(summary.ladder?.steps.count == 2)
        #expect(summary.ladder?.steps.first?.tokenUsage?.tokens.input == 100)
        #expect(summary.ladder?.label == "escalated from haiku, low effort → sonnet, medium effort: checks failed")
        #expect(summary.ladder?.steps.last?.tokenUsage == nil)
    }

    @Test func projectsDecodeAndFilterSessionFamilies() throws {
        let wire = #"""
        {"type":"projects","projects":[
          {"id":"p","name":"Work","root":"/repo","sessions_open":2},
          {"id":"q","root":"/other"}
        ]}
        """#
        guard case .projects(let projects) = try decode(ServerMsg.self, wire) else {
            Issue.record("Expected projects")
            return
        }
        #expect(projects.map(\.id) == ["p", "q"])
        #expect(projects.map(\.name) == ["Work", "other"])
        #expect(projects.map(\.sessionsOpen) == [2, 0])

        let lead = try decode(SessionSummary.self, #"{"id":"L","agent":"claude","native_id":"l","shared":true,"status":"working","created_ms":0,"updated_ms":0,"last_seq":0,"project":"p"}"#)
        let helper = try decode(SessionSummary.self, #"{"id":"H","agent":"codex","native_id":"h","shared":true,"status":"needs_approval","created_ms":0,"updated_ms":0,"last_seq":0,"helper_of":"L","project":"p"}"#)
        let elsewhere = try decode(SessionSummary.self, #"{"id":"E","agent":"claude","native_id":"e","shared":true,"status":"needs_approval","created_ms":0,"updated_ms":0,"last_seq":0,"project":"q"}"#)
        let old = try decode(SessionSummary.self, #"{"id":"O","agent":"claude","native_id":"o","shared":true,"status":"needs_approval","created_ms":0,"updated_ms":0,"last_seq":0}"#)
        #expect(old.project == nil)
        #expect(helper.helperOf == lead.id)
        let sessions = [old, lead, helper, elsewhere]
        let all = ProjectFilter(projectID: nil)
        #expect(all.sessions(in: sessions) == sessions)
        #expect(all.waitingElsewhere(in: sessions) == 0)
        let selected = ProjectFilter(projectID: projects[0].id)
        #expect(selected.sessions(in: sessions) == [lead, helper])
        #expect(selected.waitingElsewhere(in: sessions) == 2)
        #expect(selected.waitingElsewhere(in: sessions + [elsewhere]) == 3)
        #expect(ProjectFilter(projectID: "q").sessions(in: sessions) == [elsewhere])
    }

    @Test func agentUpdatedDecodesWithAFalseDefault() throws {
        let base = #""id":"A","agent":"codex","native_id":"a","shared":true,"status":"waiting","created_ms":0,"updated_ms":0,"last_seq":0"#
        let updated = try decode(SessionSummary.self, "{\(base),\"agent_updated\":true}")
        let plain = try decode(SessionSummary.self, "{\(base)}")
        let odd = try decode(SessionSummary.self, "{\(base),\"agent_updated\":\"yes\"}")
        #expect(updated.agentUpdated)
        #expect(!plain.agentUpdated)
        #expect(!odd.agentUpdated)
    }

    @Test func toolCallDecodes() throws {
        let e = try decode(Event.self, event(7, #"""
        {"type":"tool_call","call":"toolu_1",
         "tool":{"name":"Bash","kind":"execute","title":"Run `cargo test`","input":{"command":"cargo test"}},
         "status":"completed","output":{"type":"text","text":"ok","truncated":false}}
        """#))
        guard case .toolCall(let call, let tool, let status, let output) = e.kind else { Issue.record("wrong kind"); return }
        #expect(call == "toolu_1")
        #expect(tool.kind == .execute)
        #expect(tool.input["command"]?.string == "cargo test")
        #expect(status == .completed)
        #expect(output?.displayText == "ok")
    }

    @Test func permissionShapesDecode() throws {
        let req = try decode(EventKind.self, #"""
        {"type":"permission_requested","request":"r1","call":"toolu_1",
         "tool":{"name":"Bash","kind":"execute","title":"Run `cargo test`","input":{"command":"cargo test"}},
         "reason":null,
         "options":[{"id":"allow","kind":"allow_once","label":"Allow once"},{"id":"deny","kind":"reject_once","label":"Deny"}],
         "expires_at_ms":1000}
        """#)
        guard case .permissionRequested(_, let tool, _, let options, let exp, let decidedBy, let tokens) = req else { Issue.record("wrong kind"); return }
        #expect(decidedBy == nil)
        #expect(tokens == nil)
        #expect(options.map(\.kind) == [.allowOnce, .rejectOnce])
        #expect(exp == 1000)

        let res = try decode(EventKind.self, #"""
        {"type":"permission_resolved","request":"r1","outcome":{"outcome":"selected","option":"allow","kind":"allow_once"},"by":{"by":"phone","device":"iphone"}}
        """#)
        #expect(res == .permissionResolved(request: "r1", outcome: .selected(option: "allow", kind: .allowOnce), by: .phone("iphone")))
        let term = try decode(EventKind.self, #"{"type":"permission_resolved","request":"r1","outcome":{"outcome":"cancelled"},"by":{"by":"terminal"}}"#)
        #expect(term == .permissionResolved(request: "r1", outcome: .cancelled, by: .terminal))
        let legacy = try decode(EventKind.self, #"{"type":"permission_resolved","request":"r1","outcome":{"outcome":"sent_unconfirmed","option":"allow"},"by":{"by":"phone","device":"iphone"}}"#)
        #expect(legacy == .permissionResolved(request: "r1", outcome: .sentUnconfirmed(option: "allow"), by: .phone("iphone")))
        if case .permissionResolved(let request, let outcome, let by, let decidedBy) = legacy {
            #expect(decidedBy == nil)
            let card = PermissionItem(request: request, tool: tool, reason: nil, options: options, expiresAt: nil, resolution: (outcome, by))
            #expect(card.resolutionText == "Answer sent · Unconfirmed")
        }
    }

    @Test func messagesAndUnknownTypes() throws {
        #expect(try decode(EventKind.self, #"{"type":"user_message","text":"hi","origin":{"from":"remote","device":"iphone"}}"#)
            == .userMessage(text: "hi", fromPhone: true))
        #expect(try decode(EventKind.self, #"{"type":"assistant_message","message":"m1","text":"Done.","mode":"final"}"#)
            == .assistantMessage(id: "m1", text: "Done.", delta: false))
        // Forward compatibility: a newer daemon's event type must not break decoding.
        #expect(try decode(EventKind.self, #"{"type":"compaction_update","whatever":1}"#) == .unknown(type: "compaction_update"))
        #expect(try decode(AgentKind.self, #""gemini""#) == .unknown)
    }

    @Test func serverMessagesDecode() throws {
        let hello = try decode(ServerMsg.self, #"{"type":"hello","protocol":1,"daemon_version":"0.1.0","device_id":"D","host":"mac"}"#)
        guard case .hello(let p, _, let d, let h, let w, let usageSupported, _, let resumeSupported, _, _, _, let notifyRepliesSupported, _, _, _, _) = hello else { Issue.record("not hello"); return }
        #expect(!resumeSupported)
        #expect(!notifyRepliesSupported)
        #expect((p, d, h) == (1, "D", "mac"))
        #expect(w.isEmpty, "warnings are optional")
        #expect(!usageSupported)
        let warned = try decode(ServerMsg.self, #"{"type":"hello","protocol":1,"daemon_version":"0.1.0","device_id":"D","host":"mac","warnings":["Claude Code 2.2.0 hasn't been checked"]}"#)
        guard case .hello(_, _, _, _, let w2, _, _, _, _, _, _, _, _, _, _, _) = warned else { Issue.record("not hello"); return }
        #expect(w2.count == 1)
        let fp = String(repeating: "ab", count: 32)
        let lanHello = try decode(ServerMsg.self, #"{"type":"hello","protocol":1,"daemon_version":"0.1.0","device_id":"D","host":"mac","lan_urls":["wss://192.168.1.20:4720/v1/ws","wss://8.8.8.8:4720/v1/ws","ws://10.0.0.2:4720/v1/ws"],"lan_cert":"\#(fp)"}"#)
        guard case .hello(_, _, _, _, _, _, let lan, _, _, _, _, _, _, _, _, _) = lanHello else { Issue.record("not hello"); return }
        #expect(lan?.urls.map(\.absoluteString) == ["wss://192.168.1.20:4720/v1/ws"], "only wss on private addresses")
        #expect(lan?.cert == fp)
        guard case .hello(_, _, _, _, _, _, let none, _, _, _, _, _, _, _, _, _) = hello else { return }
        #expect(none == nil)
        let sessions = try decode(ServerMsg.self, #"""
        {"type":"sessions","sessions":[{"id":"01S","agent":"claude","native_id":"abc","cwd":"/Users/dev/work/styrman",
         "title":null,"model":"claude-opus-5-5","shared":true,"status":"needs_approval",
         "created_ms":1,"updated_ms":2,"last_seq":3}]}
        """#)
        guard case .sessions(let list) = sessions else { Issue.record("not sessions"); return }
        #expect(list.first?.status == .needsApproval)
        #expect(list.first?.repoName == "styrman")
        #expect(try decode(ServerMsg.self, #"{"type":"session_removed","id":"S"}"#) != nil)
    }

    @Test func longSessionStateAndDecisions() throws {
        let msg = try decode(ServerMsg.self, #"""
        {"type":"session_updated","session":{"id":"S","agent":"claude","native_id":"n","shared":true,
          "status":"waiting","created_ms":1,"updated_ms":2,"last_seq":3,
          "long_session":{"warning":"Long session","cache":{"id":"C","context_tokens":60001,
          "deadline_ms":120000,"resume_usd":0.30},"replacement_ready":false},
          "auto_fresh":true,"fresh_state_folder":"/state"}}
        """#)
        guard case .sessionUpdated(let s) = msg else { Issue.record("not a session"); return }
        #expect(s.longSession?.cache?.contextTokens == 60001)
        #expect(s.longSession?.warning == "Long session")
        #expect(s.autoFresh)
        #expect(s.freshStateFolder == "/state")
        let setting = try JSONSerialization.jsonObject(with: JSONEncoder().encode(
            ClientMsg.setAutoFresh(session: "S", enabled: true, stateFolder: "/state"))) as! [String: Any]
        #expect(setting["type"] as? String == "set_auto_fresh")
        #expect(setting["enabled"] as? Bool == true)
        #expect(setting["state_folder"] as? String == "/state")
        let decision = try JSONSerialization.jsonObject(with: JSONEncoder().encode(
            ClientMsg.decideCache(session: "S", offer: "C", fresh: true))) as! [String: Any]
        #expect(decision["type"] as? String == "decide_cache")
        #expect(decision["offer"] as? String == "C")
        #expect(decision["fresh"] as? Bool == true)
        let confirm = try JSONSerialization.jsonObject(with: JSONEncoder().encode(
            ClientMsg.confirmFresh(session: "S", replacement: "N"))) as! [String: Any]
        #expect(confirm["type"] as? String == "confirm_fresh")
        #expect(confirm["replacement"] as? String == "N")
        let dismiss = try JSONSerialization.jsonObject(with: JSONEncoder().encode(
            ClientMsg.dismissLongSession(session: "S"))) as! [String: Any]
        #expect(dismiss["type"] as? String == "dismiss_long_session")
        #expect(dismiss["session"] as? String == "S")
        #expect(dismiss.count == 2)
    }

    @Test func clientMessagesEncode() throws {
        let data = try JSONEncoder().encode(ClientMsg.subscribe(session: "S", sinceSeq: 4))
        let obj = try JSONSerialization.jsonObject(with: data) as! [String: Any]
        #expect(obj["type"] as? String == "subscribe")
        #expect(obj["session"] as? String == "S")
        #expect(obj["since_seq"] as? Int == 4)
        #expect(obj["tail"] == nil && obj["background"] == nil)
    }

    @Test func liveCheckMessages() throws {
        let data = try JSONEncoder().encode(ClientMsg.checkLive(sessions: ["S"]))
        #expect(try JSONDecoder().decode([String: JSONValue].self, from: data) ==
                ["type": .string("check_live"), "sessions": .array([.string("S")])])
        let reply = try decode(ServerMsg.self, #"{"type":"live_heads","heads":[{"session":"S","last_seq":7},{"session":"T","last_seq":2,"open_requests":[{"session":"T","request":"r","seq":1}]}]}"#)
        guard case .liveHeads(let heads) = reply else {
            Issue.record("Expected live heads")
            return
        }
        #expect(heads == [LiveHead(session: "S", lastSeq: 7),
                          LiveHead(session: "T", lastSeq: 2, openRequests: [PendingCard(session: "T", request: "r", seq: 1)])])
    }

    @Test func historyWindowsAreNegotiatedAndHaveIndependentCursors() throws {
        let hello = try decode(ServerMsg.self, #"{"type":"hello","protocol":1,"daemon_version":"test","device_id":"D","host":"Mac","history_windows_supported":true}"#)
        guard case .hello(_, _, _, _, _, _, _, _, _, _, _, _, let supported, _, _, _) = hello else {
            Issue.record("Expected hello")
            return
        }
        #expect(supported)
        let request = try JSONEncoder().encode(ClientMsg.getHistoryPage(session: "S", beforeSeq: 78, limit: 128))
        #expect(try JSONDecoder().decode([String: JSONValue].self, from: request) ==
                ["type": .string("get_history_page"), "session": .string("S"), "before_seq": .number(78), "limit": .number(128)])
        let window = try decode(ServerMsg.self, #"{"type":"history_window","session":"S","window_from_seq":78,"last_seq":99,"events":[],"complete":true}"#)
        guard case .historyWindow("S", 78, 99, let events, true) = window else {
            Issue.record("Expected newest window")
            return
        }
        #expect(events.isEmpty)
    }

    /// Rust: ClientMsg::Command { session, command: Command::Rename { name } }
    @Test func renameEncodesAsRustReadsIt() throws {
        let data = try JSONEncoder().encode(ClientMsg.rename(session: "S", name: "Mouse figures"))
        let obj = try JSONSerialization.jsonObject(with: data) as! [String: Any]
        #expect(obj["type"] as? String == "command")
        let cmd = obj["command"] as! [String: Any]
        #expect(cmd["type"] as? String == "rename")
        #expect(cmd["name"] as? String == "Mouse figures")
        let json = #"{"id":"S","agent":"codex","native_id":"n","shared":true,"status":"waiting","created_ms":0,"updated_ms":0,"last_seq":0,"name":"Mouse figures"}"#
        let s = try JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
        #expect(s.name == "Mouse figures")
    }

    @Test func notificationSettingsEncodeAsRustReadsThem() throws {
        // Rust: ClientMsg::SetNotifications { on, finished }
        let data = try JSONEncoder().encode(ClientMsg.setNotifications(on: true, finished: false))
        let obj = try JSONSerialization.jsonObject(with: data) as! [String: Any]
        #expect(obj["type"] as? String == "set_notifications")
        #expect(obj["on"] as? Bool == true)
        #expect(obj["finished"] as? Bool == false)
        #expect(obj["checks"] == nil)
    }

    @Test func checksNotificationChoiceAndAgentRunsMatchRust() throws {
        let data = try JSONEncoder().encode(ClientMsg.setNotifications(on: true, finished: true, checks: "all"))
        let obj = try JSONSerialization.jsonObject(with: data) as! [String: Any]
        #expect(obj["checks"] as? String == "all")
        let json = #"{"run":"r","state":"failed","summary":"failed: 1 test (a)","started_ms":1,"by_command":"styrman/main"}"#
        let brief = try JSONDecoder().decode(ChecksBrief.self, from: Data(json.utf8))
        #expect(brief.headline == "styrman/main: failed: 1 test (a)")
        #expect(brief.isBad)
        let event = #"{"type":"agent_checks",\#(json.dropFirst())"#
        let kind = try JSONDecoder().decode(EventKind.self, from: Data(event.utf8))
        guard case .checks(let shown) = kind else { Issue.record("Expected the checks row"); return }
        #expect(shown == brief)
    }
}

@Suite struct CommandTests {
    @Test func resolvePermissionMatchesRust() throws {
        // Rust: ClientMsg::Command { session, command: Command::ResolvePermission { request, option } }
        let data = try JSONEncoder().encode(ClientMsg.resolvePermission(session: "S", request: "r1", option: "allow"))
        let obj = try JSONSerialization.jsonObject(with: data) as! [String: Any]
        #expect(obj["type"] as? String == "command")
        #expect(obj["session"] as? String == "S")
        let cmd = try #require(obj["command"] as? [String: Any])
        #expect(cmd["type"] as? String == "resolve_permission")
        #expect(cmd["request"] as? String == "r1")
        #expect(cmd["option"] as? String == "allow")
    }
}

@Suite struct PromptTests {
    @Test func sendPromptMatchesRust() throws {
        let data = try JSONEncoder().encode(ClientMsg.sendPrompt(session: "S", text: "run the tests"))
        let obj = try JSONSerialization.jsonObject(with: data) as! [String: Any]
        #expect(obj["type"] as? String == "command")
        let cmd = try #require(obj["command"] as? [String: Any])
        #expect(cmd["type"] as? String == "send_prompt")
        #expect(cmd["text"] as? String == "run the tests")
    }

    @Test func stopSharingMatchesRust() throws {
        let data = try JSONEncoder().encode(ClientMsg.stopSharing(session: "S"))
        let obj = try JSONSerialization.jsonObject(with: data) as! [String: Any]
        let cmd = try #require(obj["command"] as? [String: Any])
        #expect(cmd["type"] as? String == "set_sharing")
        #expect(cmd["shared"] as? Bool == false)
    }

    @Test func queuedDecodes() throws {
        let m = try decode(ServerMsg.self, #"{"type":"prompt_queued","session":"S","text":"hi","position":2}"#)
        guard case .promptQueued(let s, let t, let p, _, _) = m else { Issue.record("wrong"); return }
        #expect((s, t, p) == ("S", "hi", 2))
    }

    @Test @MainActor func pendingClearsEvenIfTheMacLostTrack() throws {
        let t = SessionTimeline(sessionId: "S")
        t.addPending("next is codex")
        t.markDelivered("next is codex")
        #expect(t.pending.first?.delivered == true)
        // After a daemon restart the typed prompt comes back as terminal input.
        t.apply([try decode(Event.self, event(1, #"{"type":"user_message","text":"next is codex","origin":{"from":"terminal"}}"#))])
        #expect(t.pending.isEmpty)
        let d = try decode(ServerMsg.self, #"{"type":"prompt_delivered","session":"S","text":"hi"}"#)
        guard case .promptDelivered(let s, let x, _, _) = d else { Issue.record("wrong"); return }
        #expect((s, x) == ("S", "hi"))
    }

    @Test @MainActor func pendingClearsWhenDelivered() throws {
        let t = SessionTimeline(sessionId: "S")
        t.addPending("hi")
        t.markQueued("hi")
        #expect(t.pending.first?.queued == true)
        t.apply([try decode(Event.self, event(1, #"{"type":"user_message","text":"hi","origin":{"from":"remote","device":"d"}}"#))])
        #expect(t.pending.isEmpty)
    }
}

@Suite @MainActor struct PromptReceiptTests {
    @Test func recallClearsTheBubbleAndAppendsToTheLiveDraft() throws {
        let timeline = SessionTimeline(sessionId: "S")
        let id = timeline.addPending("recalled text")
        timeline.markQueued("recalled text", id: id.uuidString)
        let prompt = try #require(timeline.beginRecall(id))
        let text = prompt.text
        #expect(timeline.beginRecall(id) == nil)
        timeline.dropPending("unrelated", fromPhone: true)
        timeline.dropPending(text, fromPhone: true)
        #expect(timeline.pending.count == 1)
        timeline.finishRecall(id: id.uuidString, recalled: true, reason: nil)
        #expect(timeline.pending.isEmpty)

        let drafts = ComposerDrafts(defaults: nil)
        drafts.saveText("earlier draft", for: "S")
        var editor = "still typing"
        let editorID = UUID()
        drafts.registerEditor(editorID, for: "S", text: { editor }) { prompt in
            editor = ComposerDrafts.appending(prompt, to: editor)
            return editor
        }
        var otherDraft = "other window"
        let otherEditor = UUID()
        drafts.registerEditor(otherEditor, for: "S", text: { otherDraft }) { prompt in
            otherDraft = ComposerDrafts.appending(prompt, to: otherDraft)
            return otherDraft
        }
        drafts.restoreRecalled(text, for: "S", editorID: editorID)
        #expect(editor == "still typing\nrecalled text")
        #expect(otherDraft == "other window")
        #expect(drafts.text(for: "S") == editor)
        drafts.unregisterEditor(editorID, for: "S")
        drafts.unregisterEditor(otherEditor, for: "S")
        drafts.restoreRecalled("another prompt", for: "S", editorID: editorID)
        #expect(drafts.text(for: "S") == "still typing\nrecalled text\nanother prompt")
        #expect(otherDraft == "other window")
    }

    @Test func staleRecallEditorUsesTheSoleLiveEditor() {
        let drafts = ComposerDrafts(defaults: nil)
        drafts.saveText("stale saved draft", for: "S")
        var editor = "live typing"
        drafts.registerEditor(UUID(), for: "S", text: { editor }) { prompt in
            editor = ComposerDrafts.appending(prompt, to: editor)
            return editor
        }
        #expect(drafts.restoreRecalled("recovered", for: "S", editorID: UUID()))
        #expect(editor == "live typing\nrecovered")
        #expect(drafts.text(for: "S") == editor)
    }

    @Test func savedRecallSurvivesTypingUntilAnEditorShowsIt() {
        let drafts = ComposerDrafts(defaults: nil)
        let oldEditor = UUID()
        let first = UUID()
        let second = UUID()
        var firstText = "first editor"
        var secondText = "second editor"
        drafts.registerEditor(first, for: "S", text: { firstText }) { prompt in
            firstText = ComposerDrafts.appending(prompt, to: firstText)
            return firstText
        }
        drafts.registerEditor(second, for: "S", text: { secondText }) { prompt in
            secondText = ComposerDrafts.appending(prompt, to: secondText)
            return secondText
        }
        drafts.saveText("saved draft", for: "S")
        #expect(drafts.restoreRecalled("recovered", for: "S", editorID: oldEditor))
        #expect(firstText == "first editor" && secondText == "second editor")
        #expect(drafts.text(for: "S") == "saved draft\nrecovered")
        secondText = "more typing"
        drafts.saveText(secondText, for: "S")
        #expect(drafts.text(for: "S") == "more typing\nrecovered")

        drafts.unregisterEditor(first, for: "S")
        #expect(secondText == "more typing\nrecovered")
        drafts.saveText("intentionally edited", for: "S")
        #expect(drafts.text(for: "S") == "intentionally edited")
    }

    @Test func legacyStatusKeepsQueuedBubbleAndOriginalLocalTime() throws {
        let timeline = SessionTimeline(sessionId: "S")
        let id = timeline.addPending("legacy")
        let queued = Date(timeIntervalSince1970: 42)
        timeline.markQueued("legacy", id: id.uuidString, at: queued)
        timeline.applyPromptStatus(.queued(position: 1, at: nil, recallable: false), id: id.uuidString)
        let prompt = try #require(timeline.pending.first)
        #expect(prompt.queued && !prompt.canRecall)
        #expect(prompt.statusAt == queued)
    }

    @Test func failedRecallKeepsTheBubbleAndReason() throws {
        let timeline = SessionTimeline(sessionId: "S")
        let id = timeline.addPending("queued")
        let queued = Date(timeIntervalSince1970: 42)
        let handed = Date(timeIntervalSince1970: 90)
        timeline.markQueued("queued", id: id.uuidString, at: queued)
        #expect(timeline.pending.first?.statusAt == queued)
        #expect(timeline.pending.first?.statusLabel.hasPrefix("Queued on Mac · ") == true)
        #expect(timeline.beginRecall(id) != nil)
        timeline.markDelivered("queued", id: id.uuidString, at: handed)
        timeline.finishRecall(id: id.uuidString, recalled: false, reason: "Already handed to the agent")
        let pending = try #require(timeline.pending.first)
        #expect(pending.text == "queued")
        #expect(pending.recallFailure == "Already handed to the agent")
        #expect(pending.statusAt == handed)
        #expect(pending.statusLabel.hasPrefix("Handed to agent · ") == true)
        #expect(!pending.canRecall)
    }

    @Test func readReceiptUsesTheAgentEventTimeAndAnAppPromptId() {
        let timeline = SessionTimeline(sessionId: "S")
        let id = timeline.addPending("app prompt")
        let event = Event(session: "S", seq: 1, atMs: 120_345, source: "hook", appPromptRead: true,
                          kind: .userMessage(text: "app prompt", fromPhone: true, promptId: id.uuidString))
        let terminal = Event(session: "S", seq: 2, atMs: 121_000, source: "hook",
                             kind: .userMessage(text: "typed locally", fromPhone: false))
        let internalPrompt = Event(session: "S", seq: 3, atMs: 122_000, source: "hook",
                                   kind: .userMessage(text: "internal", fromPhone: true, promptId: "styr:internal"))
        let ambiguous = Event(session: "S", seq: 4, atMs: 123_000, source: "hook",
                              kind: .userMessage(text: "quoted legacy message", fromPhone: true, promptId: UUID().uuidString))
        timeline.addStartupPending("startup")
        #expect(timeline.pending.last?.canRecall == false)
        let startup = Event(session: "S", seq: 5, atMs: 124_000, source: "hook",
                            kind: .userMessage(text: "startup", fromPhone: true))
        timeline.apply([event, terminal, internalPrompt, ambiguous, startup])
        #expect(timeline.pending.isEmpty)
        let times: [Date] = timeline.items.compactMap { item in
            if case .user(_, _, _, _, let readAt) = item { return readAt }
            return nil
        }
        #expect(times == [event.at])
    }

    @Test func recallAndStatusTimestampsDecodeAdditively() throws {
        let old = try decode(ServerMsg.self, #"{"type":"hello","protocol":1,"daemon_version":"0.1.0","device_id":"D","host":"Mac"}"#)
        let new = try decode(ServerMsg.self, #"{"type":"hello","protocol":1,"daemon_version":"0.1.0","device_id":"D","host":"Mac","prompt_recall_supported":true}"#)
        guard case .hello(_, _, _, _, _, _, _, _, _, _, _, _, _, let oldSupport, _, _) = old,
              case .hello(_, _, _, _, _, _, _, _, _, _, _, _, _, let newSupport, _, _) = new else {
            Issue.record("Expected hello")
            return
        }
        #expect(!oldSupport && newSupport)
        let recalled = try decode(ServerMsg.self, #"{"type":"prompt_recalled","session":"S","id":"P","recalled":true}"#)
        guard case .promptRecalled("S", "P", true, nil, false) = recalled else {
            Issue.record("Expected successful recall")
            return
        }
        let delivered = try decode(ServerMsg.self, #"{"type":"prompt_delivered","session":"S","id":"P","text":"go","at_ms":12345}"#)
        guard case .promptDelivered("S", "go", "P", let at) = delivered else {
            Issue.record("Expected handoff")
            return
        }
        #expect(at == Date(timeIntervalSince1970: 12.345))
        let status = try decode(ServerMsg.self, #"{"type":"prompt_status","session":"S","id":"P","state":"queued","position":2,"at_ms":12345,"recallable":false}"#)
        guard case .promptStatus("S", "P", .queued(2, let queuedAt, false)) = status else {
            Issue.record("Expected authoritative queue state")
            return
        }
        #expect(queuedAt == at)
    }

    @Test func outstandingRecallReplaysAfterRelaunchEvenIfTheBubbleWasRemoved() throws {
        let suite = "styrman-prompt-receipt-\(UUID())"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let drafts = ComposerDrafts(defaults: defaults)
        drafts.saveText("draft", for: "S")
        let credentials = Credentials(wsURL: URL(string: "ws://test.invalid/v1/ws")!,
                                      token: "test", deviceId: "device", host: "Test")
        let outbound = RecallTestDaemon()
        var first: DaemonConnection? = DaemonConnection(local: outbound, credentials: credentials,
                                                        outboxDefaults: defaults, recallDrafts: drafts)
        let timeline = try #require(first).timeline(for: "S")
        let id = timeline.addPending("recalled after restart")
        timeline.markQueued("recalled after restart", id: id.uuidString)
        first?.recallPrompt(session: "S", id, editorID: UUID())
        #expect(outbound.recalls == [id.uuidString])
        timeline.dropPending("", promptId: id.uuidString)
        first = nil

        let replay = RecallTestDaemon()
        let reopened = DaemonConnection(local: replay, credentials: credentials,
                                        outboxDefaults: defaults, recallDrafts: drafts)
        #expect(replay.recalls == [id.uuidString])
        reopened.timeline(for: "S").dropPending("", promptId: id.uuidString)
        reopened.receiveLocal(.promptRecalled(session: "S", id: id.uuidString, recalled: true, reason: nil))
        #expect(drafts.text(for: "S") == "draft\nrecalled after restart")
        #expect(defaults.data(forKey: "outbox-device") == nil)
    }

    @Test func finalRecallRefusalKeepsTextAcrossReconnectAndRelaunchUntilDismissed() throws {
        let suite = "styrman-refused-recall-\(UUID())"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let credentials = Credentials(wsURL: URL(string: "ws://test.invalid/v1/ws")!,
                                      token: "test", deviceId: "device", host: "Test")
        let outbound = RecallTestDaemon()
        let connection = DaemonConnection(local: outbound, credentials: credentials, outboxDefaults: defaults)
        let timeline = connection.timeline(for: "forgotten")
        let id = timeline.addPending("only copy")
        timeline.markQueued("only copy", id: id.uuidString)
        connection.recallPrompt(session: "forgotten", id, editorID: UUID())
        #expect(outbound.recalls == [id.uuidString])
        timeline.dropPending("", promptId: id.uuidString)
        connection.receiveLocal(.sessionRemoved(id: "forgotten"))
        connection.receiveLocal(.promptRecalled(session: "forgotten", id: id.uuidString, recalled: false,
                                                 reason: "This prompt can't be recalled from the app"))
        timeline.applyPromptStatus(.gone, id: id.uuidString)
        timeline.dropPending("only copy", fromPhone: true)
        timeline.dropPending("", promptId: id.uuidString)
        timeline.markInFlightUnconfirmed()
        #expect(timeline.pending.first?.text == "only copy")
        #expect(!timeline.hasResendable)
        outbound.start(on: connection)
        #expect(outbound.recalls == [id.uuidString])

        let replay = RecallTestDaemon()
        let reopened = DaemonConnection(local: replay, credentials: credentials, outboxDefaults: defaults)
        #expect(replay.recalls.isEmpty)
        #expect(reopened.refusedRecalls.first?.text == "only copy")
        #expect(reopened.timeline(for: "forgotten").pending.first?.recallRefused == true)
        reopened.dismissPending(session: "forgotten", id)
        #expect(reopened.refusedRecalls.isEmpty)
        #expect(defaults.data(forKey: "outbox-device") == nil)
    }
}

@MainActor
private final class RecallTestDaemon: LocalDaemon {
    let host = "Test"
    var recalls: [String] = []

    func start(on connection: DaemonConnection) {
        connection.receiveLocal(.hello(protocolVersion: 1, daemonVersion: "test", deviceId: "device",
                                       host: host, warnings: [], usageSupported: false, lan: nil,
                                       promptRecallSupported: true))
    }

    func send(_ message: ClientMsg, on connection: DaemonConnection) -> Bool {
        if case .recallPrompt(_, let id) = message { recalls.append(id) }
        return true
    }

    func request(_ path: String, query: [URLQueryItem], method: String, body: Data?,
                 on connection: DaemonConnection) throws -> (Data, Int) {
        (Data(), 404)
    }
}

@Suite struct PairingTests {
    @Test func parsesTheLinkStyrPairPrints() throws {
        // Same string as `link_is_url_safe` in crates/styr-core/src/phone.rs.
        let url = URL(string: "styrman://pair?v=1&url=ws%3A%2F%2F100.1.2.3%3A4719&code=AB%20CD&name=Mac%20mini")!
        let link = try #require(PairingLink(url: url))
        #expect(link.wsURL.absoluteString == "ws://100.1.2.3:4719")
        #expect(link.code == "AB CD")
        #expect(link.host == "Mac mini")
        #expect(link.httpBase.absoluteString == "http://100.1.2.3:4719")
    }

    @Test func rejectsForeignLinks() {
        #expect(PairingLink(url: URL(string: "https://example.com/pair?url=ws://x&code=1")!) == nil)
        #expect(PairingLink(url: URL(string: "styrman://pair?url=http%3A%2F%2Fx&code=1")!) == nil)
        #expect(PairingLink(url: URL(string: "styrman://pair?url=ws%3A%2F%2Fx")!) == nil)
    }

    @Test func manualEntryFillsDefaults() throws {
        let link = try #require(PairingLink(address: "100.126.198.54", code: "ABCDE-FGHJK"))
        #expect(link.wsURL.absoluteString == "ws://100.126.198.54:4719/v1/ws")
        #expect(PairingLink(address: "  ", code: "X") == nil)
    }
}

@Suite @MainActor struct TimelineTests {
    private func events(_ kinds: [String]) throws -> [Event] {
        try kinds.enumerated().map { i, k in try decode(Event.self, event(UInt64(i + 1), k)) }
    }

    @Test func commandComparisonSurvivesReplay() throws {
        let tool = #"{"name":"Bash","kind":"execute","title":"Run git push","input":{"command":"git push --force prod"}}"#
        for (field, expected) in [(#"["--force","prod"]"#, ["--force", "prod"]), ("[]", []), ("42", nil)] as [(String, [String]?)] {
            let timeline = SessionTimeline(sessionId: "S")
            timeline.apply(try events([
                #"{"type":"permission_requested","request":"r","tool":\#(tool),"options":[],"new_command_tokens":\#(field)}"#
            ]))
            let item = try #require(timeline.openPermissions.first)
            #expect(item.commandComparison?.tokens == expected)
        }
    }

    @Test func changedCommandContextAndLongPreviews() throws {
        let timeline = SessionTimeline(sessionId: "S")
        timeline.apply(try events([
            #"{"type":"permission_requested","request":"r","tool":{"name":"Bash","kind":"execute","title":"Run","input":{}},"options":[],"new_command_tokens":[],"command_folder_changed":true,"command_flags_removed":true}"#
        ]))
        let diff = try #require(timeline.openPermissions.first?.commandComparison)
        #expect(diff.tokens.isEmpty && diff.folderChanged && diff.flagsRemoved)
        let preview = CommandComparisonLine.preview(Array(repeating: "first\nsecond", count: 80))
        #expect(preview.more == 77)
        #expect(!preview.text.contains("\n"))
    }

    @Test func permissionDecisionMovesFromOpenCardToResolution() throws {
        let tool = #"{"name":"Bash","kind":"execute","title":"Run cargo test","input":{"command":"cargo test"}}"#
        func rule(_ text: String) -> String {
            #"""
            {"kind":"workspace_rule","text":"\#(text)","scope":"workspace","scope_name":"styrman","workspace_id":"W1",
             "change_at":"Settings › Notes & rules › Approval rules","changed_by":"a team owner","destination":"workspace_rules"}
            """#
        }
        let openRule = rule("Requires an approver under workspace rule ‘cargo test’")
        let resolvedRule = rule("Denied by workspace rule ‘cargo test’")
        let full = try events([
            #"{"type":"permission_requested","request":"r","tool":\#(tool),"options":[],"decided_by":\#(openRule)}"#,
            #"{"type":"permission_resolved","request":"r","outcome":{"outcome":"selected","option":"deny","kind":"reject_once"},"by":{"by":"daemon"},"decided_by":\#(resolvedRule)}"#,
            #"{"type":"notice","level":"warning","text":"Denied by workspace rules"}"#,
        ])
        let timeline = SessionTimeline(sessionId: "S")
        timeline.apply(full.prefix(1))
        let open = try #require(timeline.openPermissions.first?.decision)
        #expect(open.text == "Requires an approver under workspace rule ‘cargo test’")
        #expect(open.workspaceID == "W1")
        #expect(open.destination == .workspaceRules)

        timeline.apply(full.dropFirst())
        #expect(timeline.openPermissions.isEmpty)
        #expect(timeline.items.count == 1)
        guard case .permission(_, let closed) = timeline.items.first else {
            Issue.record("Expected permission row")
            return
        }
        #expect(closed.isDenied)
        #expect(closed.decision?.displayText == "Denied by workspace rule ‘cargo test’ in styrman · change in Settings › Notes & rules › Approval rules (a team owner)")
        #expect(closed.decision?.destination == .workspaceRules)
        let separatelyDecoded = try decode(PermissionDecision.self, resolvedRule)
        let displayedDecision = try #require(closed.decision)
        #expect(displayedDecision == separatelyDecoded)
        #expect(Set([displayedDecision, separatelyDecoded]).count == 1)

        let laterNotice = try decode(Event.self, event(4, #"{"type":"notice","level":"warning","text":"Denied by workspace rules"}"#))
        timeline.apply([laterNotice])
        #expect(timeline.items.count == 2)

        let manual = SessionTimeline(sessionId: "S")
        let manualResolution = try decode(Event.self, event(2, #"{"type":"permission_resolved","request":"r","outcome":{"outcome":"selected","option":"deny","kind":"reject_once"},"by":{"by":"terminal"}}"#))
        manual.apply([full[0], manualResolution, full[2]])
        guard case .permission(_, let manuallyClosed) = manual.items.first else {
            Issue.record("Expected permission row")
            return
        }
        #expect(manuallyClosed.decision == nil)
        #expect(manual.items.count == 2)
    }

    @Test func windowAndOlderPagesProduceTheSameTimelineAsForwardReplay() async throws {
        let tool = #"{"name":"Bash","kind":"execute","title":"Run ls","input":{"command":"ls"}}"#
        let full = try events([
            #"{"type":"turn_started"}"#,
            #"{"type":"user_message","text":"Earlier","origin":{"from":"remote"},"prompt_id":"AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"}"#,
            #"{"type":"permission_requested","request":"r","tool":\#(tool),"options":[]}"#,
            #"{"type":"reasoning","message":"old","text":"Earlier thought","mode":"delta"}"#,
            #"{"type":"assistant_message","message":"m1","text":"Old reply","mode":"final"}"#,
            #"{"type":"tool_call","call":"c","tool":\#(tool),"status":"pending"}"#,
            #"{"type":"turn_started"}"#,
            #"{"type":"user_message","text":"Current","origin":{"from":"terminal"}}"#,
            #"{"type":"reasoning","message":"new","text":"New thought","mode":"delta"}"#,
            #"{"type":"assistant_message","message":"m2","text":"Current reply","mode":"delta"}"#,
            #"{"type":"tool_call","call":"c","tool":\#(tool),"status":"completed"}"#,
            #"{"type":"permission_resolved","request":"r","outcome":{"outcome":"cancelled"},"by":{"by":"terminal"}}"#,
            #"{"type":"assistant_message","message":"m2","text":" continues","mode":"delta"}"#,
        ])
        let expected = SessionTimeline(sessionId: "S")
        expected.apply(full)
        let opened = SessionTimeline(sessionId: "S")
        let earlier = try #require(UUID(uuidString: "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"))
        opened.restore(id: earlier, text: "Earlier", unconfirmed: true)
        opened.acceptWindow([full[2]] + Array(full[6..<10]), from: 7, through: 10)
        opened.isLive = true
        let pending = opened.addPending("Unrelated pending message", outbox: true)
        #expect(opened.loaded && opened.historyBefore == 7)
        #expect(opened.openPermissions.map(\.request) == ["r"])
        #expect(opened.activeFollowUpTurn == 7)
        let earlierFollowUp = FollowUpDraft(text: "Follow up", turnStart: 1)
        #expect(opened.followUpCompletion(for: earlierFollowUp, summary: nil) == nil)
        opened.apply(Array(full[10...]))
        #expect(opened.openPermissions.isEmpty)
        await opened.prependHistory(Array(full[3..<6]), before: 7, next: 4)
        #expect(opened.lastSeq == 13 && opened.isLive)
        #expect(opened.openPermissions.isEmpty)
        #expect(opened.pending.map(\.id) == [earlier, pending])
        await opened.prependHistory(Array(full[..<3]), before: 4, next: 1)
        #expect(opened.historyBefore == nil && opened.lastSeq == 13)
        #expect(opened.items == expected.items)
        #expect(opened.pending.map(\.id) == [pending])
        #expect(opened.openPermissions == expected.openPermissions)
        #expect(opened.followUpCompletion(for: earlierFollowUp, summary: nil) ==
                .init(replyID: "5", outcome: .interrupted))
        #expect(opened.conversationHistory.rows.map(\.id) == expected.conversationHistory.rows.map(\.id))
        #expect(opened.textRows(working: true).map(\.id) == expected.textRows(working: true).map(\.id))
        #expect(opened.items.compactMap { item in
            if case .reasoning(_, let notes) = item { return notes }
            return nil
        } == [["Earlier thought"], ["New thought"]])
    }

    @Test func olderPromptEchoWithoutAnIDOnlyReconcilesPromptsPendingAtOpen() async throws {
        let t = SessionTimeline(sessionId: "S")
        let attempted = UUID()
        t.restore(id: attempted, text: "Earlier prompt", unconfirmed: true)
        let full = try events([
            #"{"type":"user_message","text":"Earlier prompt","origin":{"from":"terminal"}}"#,
            #"{"type":"user_message","text":"New prompt","origin":{"from":"terminal"}}"#,
            #"{"type":"assistant_message","message":"m","text":"Reply","mode":"final"}"#,
        ])
        t.acceptWindow([full[2]], from: 3, through: 3)
        t.isLive = true
        let new = t.addPending("New prompt")
        await t.prependHistory(Array(full.prefix(2)), before: 3, next: 1)
        #expect(t.pending.map(\.id) == [new])
    }

    @Test func foldsToolLifecycleAndPermissions() throws {
        let tool = #"{"name":"Bash","kind":"execute","title":"Run `ls`","input":{"command":"ls"}}"#
        let t = SessionTimeline(sessionId: "S")
        t.apply(try events([
            #"{"type":"sharing_changed","shared":true}"#,
            #"{"type":"user_message","text":"list files","origin":{"from":"terminal"}}"#,
            #"{"type":"tool_call","call":"c1","tool":\#(tool),"status":"pending","output":null}"#,
            #"{"type":"permission_requested","request":"r1","call":null,"tool":\#(tool),"reason":null,"options":[],"expires_at_ms":null}"#,
        ]))
        #expect(t.items.count == 4)
        #expect(t.openPermissions.count == 1)

        // Later events update in place; replays (seq ≤ lastSeq) are ignored.
        let more = try [
            #"{"type":"permission_resolved","request":"r1","outcome":{"outcome":"cancelled"},"by":{"by":"terminal"}}"#,
            #"{"type":"tool_call","call":"c1","tool":\#(tool),"status":"completed","output":{"type":"text","text":"a\nb","truncated":false}}"#,
            #"{"type":"assistant_message","message":"m","text":"Two files.","mode":"final"}"#,
        ].enumerated().map { i, k in try decode(Event.self, event(UInt64(5 + i), k)) }
        t.apply(more)
        t.apply(more)
        #expect(t.lastSeq == 7)
        #expect(t.items.count == 5)
        #expect(t.openPermissions.isEmpty)
        guard case .tool(_, let item) = t.items[2] else { Issue.record("tool row moved"); return }
        #expect(item.status == .completed)
        guard case .permission(_, let p) = t.items[3] else { Issue.record("permission row moved"); return }
        #expect(p.resolutionText == "Answered in the terminal")
        var closed = p
        closed.resolution = (.cancelled, .daemon)
        #expect(closed.resolutionText == "Request closed")
    }

    @Test func streamedTextMerges() throws {
        let t = SessionTimeline(sessionId: "S")
        t.apply(try events([
            #"{"type":"assistant_message","message":"m","text":"Hel","mode":"delta"}"#,
            #"{"type":"assistant_message","message":"m","text":"lo","mode":"delta"}"#,
        ]))
        guard case .assistant(_, let text, _) = t.items.first else { Issue.record("no message"); return }
        #expect(text == "Hello")
        #expect(t.items.count == 1)
    }
}

@Suite struct DisplayTests {
    @Test func toolTitlesAreShortened() {
        let bash = ToolInfo(name: "Bash", kind: .execute, title: "Run `ls -la`", input: .object(["command": .string("ls -la")]), locations: nil)
        #expect(displayTitle(bash, cwd: "/r") == "ls -la")
        let edit = ToolInfo(name: "Edit", kind: .edit, title: "Edit /Users/dev/work/app/src/main.rs", input: .null, locations: nil)
        #expect(displayTitle(edit, cwd: "/Users/dev/work/app") == "Edit src/main.rs")
        #expect(displayTitle(edit, cwd: nil) == edit.title)
    }
}

@Suite struct NewSessionTests {
    @Test func startSessionMatchesRust() throws {
        let data = try JSONEncoder().encode(ClientMsg.startSession(agent: .codex, cwd: "/Users/me/work/x", prompt: "hi"))
        let obj = try JSONSerialization.jsonObject(with: data) as! [String: Any]
        #expect(obj["type"] as? String == "start_session")
        #expect(obj["agent"] as? String == "codex")
        #expect(obj["cwd"] as? String == "/Users/me/work/x")
        #expect(obj["prompt"] as? String == "hi")
        let list = try JSONSerialization.jsonObject(with: JSONEncoder().encode(ClientMsg.listFolders(path: nil))) as! [String: Any]
        #expect(list["type"] as? String == "list_folders")
        #expect(list["path"] == nil)
    }

    @Test func startLeadMatchesRust() throws {
        let encoder = JSONEncoder()
        let defaultLead = try JSONSerialization.jsonObject(with: encoder.encode(ClientMsg.startLead())) as! [String: Any]
        #expect(defaultLead["type"] as? String == "start_lead")
        #expect(defaultLead["agent"] == nil)
        #expect(defaultLead["name"] == nil)
        let agyLead = try JSONSerialization.jsonObject(with: encoder.encode(
            ClientMsg.startLead(agent: .antigravity, name: "Captain Nimbus"))) as! [String: Any]
        #expect(agyLead["type"] as? String == "start_lead")
        #expect(agyLead["agent"] as? String == "agy")
        #expect(agyLead["name"] as? String == "Captain Nimbus")
        #expect(defaultLead["replace"] == nil)
        let replaceLead = try JSONSerialization.jsonObject(with: encoder.encode(ClientMsg.startLead(replace: true))) as! [String: Any]
        #expect(replaceLead["replace"] as? Bool == true)
        #expect(replaceLead["replaces"] == nil)
        let pinned = try JSONSerialization.jsonObject(with: encoder.encode(ClientMsg.startLead(replace: true, replaces: "L1"))) as! [String: Any]
        #expect(pinned["replaces"] as? String == "L1")
    }

    @Test func startSessionCarriesItsSize() throws {
        let data = try JSONEncoder().encode(ClientMsg.startSession(agent: .claude, cwd: "/x", prompt: nil, size: .small))
        let obj = try JSONSerialization.jsonObject(with: data) as! [String: Any]
        #expect(obj["size"] as? String == "small")
        let plain = try JSONSerialization.jsonObject(with: JSONEncoder().encode(
            ClientMsg.startSession(agent: .claude, cwd: "/x", prompt: nil))) as! [String: Any]
        #expect(plain["size"] == nil, "no size: the agent's default, and older daemons see nothing new")
    }

    @Test func startSessionSaysWhenApiBillingIsAllowed() throws {
        let plain = try JSONSerialization.jsonObject(with: JSONEncoder().encode(
            ClientMsg.startSession(agent: .claude, cwd: "/x", prompt: nil))) as! [String: Any]
        #expect(plain["allow_api_billing"] == nil)
        let allowed = try JSONSerialization.jsonObject(with: JSONEncoder().encode(
            ClientMsg.startSession(agent: .claude, cwd: "/x", prompt: nil, allowApiBilling: true))) as! [String: Any]
        #expect(allowed["allow_api_billing"] as? Bool == true)
    }

    @Test func sizeTableMessagesMatchRust() throws {
        let set = try JSONSerialization.jsonObject(with: JSONEncoder().encode(
            ClientMsg.setSize(agent: .claude, size: .small, model: "sonnet", effort: "low"))) as! [String: Any]
        #expect(set["type"] as? String == "set_size")
        #expect(set["agent"] as? String == "claude")
        #expect(set["size"] as? String == "small")
        #expect(set["model"] as? String == "sonnet")
        #expect(set["effort"] as? String == "low")
        let reset = try JSONSerialization.jsonObject(with: JSONEncoder().encode(ClientMsg.resetSizes(agent: nil))) as! [String: Any]
        #expect(reset["type"] as? String == "reset_sizes")
        #expect(reset["agent"] == nil)
        let get = try JSONSerialization.jsonObject(with: JSONEncoder().encode(ClientMsg.getSizes)) as! [String: Any]
        #expect(get["type"] as? String == "get_sizes")

        // The shape `ServerMsg::Sizes` has in wire_shape.rs.
        let json = """
        {"type": "sizes", "table": {"agents": [
          {"agent": "claude", "small": {"model": "haiku", "effort": "low"},
           "medium": {"model": "sonnet", "effort": "medium"}, "large": {"model": "opus", "effort": "high"}},
          {"agent": "codex", "small": {"effort": "low"}, "medium": {"effort": "medium"}, "large": {"effort": "high"}},
          {"agent": "somethingnew", "small": {}, "medium": {}, "large": {}}]}}
        """
        guard case .sizes(let t) = try decode(ServerMsg.self, json) else { Issue.record("not sizes"); return }
        #expect(t.agents.map(\.agent) == [.claude, .codex], "an unknown agent is left out")
        #expect(t.agents[0].entry(.small).label == "haiku, low effort")
        #expect(t.agents[1].entry(.large).label == "default model, high effort")
        #expect(NewSessionView.sizeFooter(table: t, agent: .claude, size: .large)
                == "Claude starts on opus, high effort (Settings › Model by task size).")
    }

    @Test func jobOutcomeDecodesQueuedAndFutureValues() throws {
        #expect(try JSONDecoder().decode(JobOutcome.self, from: Data(#""queued""#.utf8)) == .queued)
        #expect(try JSONDecoder().decode(JobOutcome.self, from: Data(#""future""#.utf8)) == .unknown)
    }

    @Test func usageQueueAndAssumedReadingDecode() throws {
        let queued = """
        {"type":"usage_queue","starts":[
          {"id":"q1","title":"job lint","agent":"codex","substitute":"antigravity",
           "reset_ms":1764000000000,"deadline_ms":null,"state":"waiting","suggested":"wait",
           "reason":"Usage limit reached","note":"Decision saved.","session":null}]}
        """
        guard case .usageQueue(let starts) = try decode(ServerMsg.self, queued) else {
            Issue.record("Expected queued starts")
            return
        }
        let start = try #require(starts.first)
        #expect(start.state.pending)
        #expect(start.status.hasPrefix("Queued for Codex"))
        #expect(start.title(for: .substitute) == "Use agy now")
        let command = try JSONSerialization.jsonObject(with: JSONEncoder().encode(
            ClientMsg.decideStart(id: start.id, choice: .cancel)
        )) as? [String: String]
        #expect(command == ["type": "decide_start", "id": "q1", "choice": "cancel"])

        let budget = try decode(Budget.self, """
        {"at_ms":2000,"agents":[{"agent":"codex","probe_ok_ms":2000,"windows":[
        {"kind":"weekly","used_fraction":0,"observed_at_ms":1000,"source":"assumed","confidence":"low"}]}]}
        """)
        #expect(budget.agents.first?.windows.first?.source == "assumed")
        #expect(budget.agents.first?.windows.first?.observedAtMs == 1000)
        #expect(budget.agents.first?.windows.first?.confidence == "low")
        #expect(budget.agents.first?.probeOkMs == 2000)
    }

    @Test func usagePaceDecodesAndOldDaemonsHaveNone() throws {
        let old = try decode(ServerMsg.self, #"{"type":"usage","providers":[],"budget":{"at_ms":1,"agents":[]}}"#)
        guard case .usage(_, let oldBudget) = old else { Issue.record("not usage"); return }
        #expect(oldBudget?.pace == nil)
        let frame = """
        {"type":"usage","providers":[],"budget":{"at_ms":1,"agents":[]},
         "pace":{"gear":"auto","effective":"eco","forecasts":[
           {"agent":"claude","exhausts_at_ms":5000,"resets_at_ms":9000},
           {"agent":"codex","resets_at_ms":9000}],
          "free":{"claude_percent":25,"codex_percent":15,"until_ms":7000}}}
        """
        guard case .usage(_, let budget) = try decode(ServerMsg.self, frame), let pace = budget?.pace else {
            Issue.record("no pace"); return
        }
        #expect(pace.gear == "auto" && pace.effective == "eco")
        #expect(pace.free?.claudePercent == 25 && pace.free?.untilMs == 7000)
        let clock: (Int64) -> String = { "t\($0 / 1000)" }
        #expect(pace.forecasts[0].sentence(clock: clock) == "Claude: at this pace, empty t5, resets t9.")
        #expect(pace.forecasts[1].sentence(clock: clock) == "Codex: at this pace, lasts until it resets t9.")
    }

    @Test func aSizedSessionSaysWhatItGotAndWhy() throws {
        let json = """
        {"id": "S", "agent": "claude", "native_id": "n", "cwd": "/r", "title": null, "model": "haiku",
         "shared": true, "status": "waiting", "created_ms": 1, "updated_ms": 2, "last_seq": 3,
         "size": {"size": "small", "inferred": true, "model": "haiku", "effort": "low",
                  "why": "guessed small task (4 words) → haiku (low effort)",
                  "substitution": "Requested codex. Started claude (haiku) because codex is out."}}
        """
        let s = try decode(SessionSummary.self, json)
        #expect(s.size?.size == .small)
        #expect(s.size?.inferred == true)
        #expect(s.size?.why == "guessed small task (4 words) → haiku (low effort)")
        #expect(s.size?.short == "Small · haiku · low")
        #expect(s.size?.substitution == "Requested codex. Started claude (haiku) because codex is out.")
        // Only a model asked for: no size. A shape this app doesn't know doesn't break the session.
        let named = try decode(SessionSummary.self, json.replacingOccurrences(
            of: #""size": "small", "inferred": true, "#, with: ""))
        #expect(named.size?.size == nil)
        #expect(named.size?.model == "haiku")
        let odd = try decode(SessionSummary.self, json.replacingOccurrences(of: #""size": {"#, with: #""size": [1], "x": {"#))
        #expect(odd.size == nil)
        #expect(odd.id == "S")
    }

    @Test func foldersDecode() throws {
        let json = """
        {"type": "folders", "listing": {"path": "/Users/me/work", "parent": "/Users/me", "home": "/Users/me",
         "entries": [{"name": "x", "path": "/Users/me/work/x", "is_repo": true}],
         "recent": ["/Users/me/work/x"], "agents": ["claude", "codex"]}}
        """
        guard case .folders(let l) = try decode(ServerMsg.self, json) else { Issue.record("not folders"); return }
        #expect(l.entries.first?.isRepo == true)
        #expect(l.agents == [.claude, .codex])
        #expect(l.display("/Users/me/work/x") == "~/work/x")
        #expect(l.display("/Users/me") == "~")
        guard case .sessionStarting(let s) = try decode(ServerMsg.self, #"{"type": "session_starting", "session": "S"}"#) else {
            Issue.record("not session_starting"); return
        }
        #expect(s == "S")
    }
}

/// One unreadable event must never break the stream (it would come back on every
/// reconnect and drop the connection again).
@Suite struct RobustDecodingTests {
    @Test func aBadEventInABatchIsSkippedAndTheRestKept() throws {
        let json = """
        {"type": "events", "session": "S", "events": [
          {"session": "S", "seq": 1, "at_ms": 0, "source": "hook", "kind": {"type": "user_message", "text": "hi", "origin": {"from": "terminal"}}},
          {"session": "S", "seq": 2, "at_ms": 0, "source": "hook", "kind": {"type": "permission_requested", "request": 42}},
          "not even an object",
          {"session": "S", "seq": 3, "at_ms": 0, "source": "hook", "kind": {"type": "notice", "text": "ok", "level": "info"}}
        ]}
        """
        let msg = try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8))
        guard case .events(_, let events) = msg else { Issue.record("not events"); return }
        #expect(events.map(\.seq) == [1, 2, 3], "the broken event still counts (as unknown), the non-event is skipped")
        if case .unknown(let type) = events[1].kind { #expect(type == "permission_requested") } else { Issue.record("expected unknown") }
    }

    @Test func aLiveEventWithAnOddValueStillDecodes() throws {
        let json = #"{"type": "event", "event": {"session": "S", "seq": 9, "at_ms": 1, "source": "pty", "kind": {"type": "permission_requested", "request": "r", "tool": {"name": "x", "kind": "execute", "title": "t", "input": null}, "options": [{"id": "o", "kind": "some_new_kind", "label": "Maybe"}]}}}"#
        let msg = try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8))
        guard case .event(let e) = msg else { Issue.record("not event"); return }
        #expect(e.seq == 9)
    }
}

@Suite @MainActor struct SendConfirmationTests {
    @Test func possiblyDeliveredBatchRequiresExplicitReview() throws {
        let timeline = SessionTimeline(sessionId: "S")
        let first = timeline.addPending("first")
        timeline.markUnconfirmed(first)
        let json = #"{"type":"prompt_reviews","session":"S","reviews":[{"batch":"offer","text":"first\n\nsecond","prompt_ids":["\#(first.uuidString)"]}]}"#
        guard case .promptReviews(_, let reviews) = try decode(ServerMsg.self, json) else {
            Issue.record("expected prompt review")
            return
        }
        timeline.applyPromptReviews(reviews)
        #expect(timeline.pending.count == 1)
        #expect(timeline.pending.first?.reviewBatch == "offer")
        timeline.markInFlightUnconfirmed()
        #expect(timeline.takeResendable().isEmpty)
        timeline.applyPromptReviews([])
        #expect(timeline.pending.isEmpty)
    }

    @Test func acceptedStartupPromptStaysOffTheResendQueue() throws {
        let timeline = SessionTimeline(sessionId: "S")
        timeline.addStartupPending("start this")
        timeline.markInFlightUnconfirmed()
        #expect(timeline.takeResendable().isEmpty)
        let json = #"{"type":"prompt_reviews","session":"S","reviews":[{"batch":"startup","text":"start this","prompt_ids":[],"includes_anonymous":true}]}"#
        guard case .promptReviews(_, let reviews) = try decode(ServerMsg.self, json) else {
            Issue.record("expected startup prompt review")
            return
        }
        timeline.applyPromptReviews(reviews)
        #expect(timeline.pending.count == 1)
        #expect(timeline.pending.first?.reviewBatch == "startup")
    }

    @Test func timeoutTargetsTheOriginalSendAndLateConfirmationClearsIt() {
        let t = SessionTimeline(sessionId: "S")
        let first = t.addPending("hello")
        let second = t.addPending("hello")
        t.markUnconfirmed(second)
        #expect(t.pending.map(\.unconfirmed) == [false, true])
        t.markQueued("hello")
        t.markUnconfirmed(first)
        #expect(t.pending.map(\.unconfirmed) == [false, true])
        t.markQueued("hello")
        #expect(t.pending.map(\.unconfirmed) == [false, false])
    }
}

@Suite struct OptionLabelTests {
    @Test func longCodexOptionsAreShortened() {
        let (h, c) = OptionLabel.split("Yes, and don't ask again for commands that start with `xcodebuild -project ios/Styrman.xcodeproj -quiet`")
        #expect(h == "Always allow commands starting with")
        #expect(c == "xcodebuild -project ios/Styrman.xcodeproj -quiet")
        #expect(OptionLabel.split("Yes, proceed").0 == "Allow once")
        #expect(OptionLabel.split("No, and tell Codex what to do differently").0 == "Deny and tell Codex what to do")
        #expect(OptionLabel.split("Allow once") == ("Allow once", nil), "Claude's labels stay as they are")
    }
}

@Suite struct FolderPickerTests {
    @Test func createFolderMatchesRust() throws {
        let obj = try JSONSerialization.jsonObject(with: JSONEncoder().encode(ClientMsg.createFolder(parent: "/Users/me/work", name: "new app"))) as! [String: Any]
        #expect(obj["type"] as? String == "create_folder")
        #expect(obj["parent"] as? String == "/Users/me/work")
        #expect(obj["name"] as? String == "new app")
    }

    @Test func listingsCarryFilesAndBranch() throws {
        let json = #"{"type": "folders", "listing": {"path": "/Users/me/work", "parent": "/Users/me", "home": "/Users/me", "entries": [], "recent": [], "agents": ["codex"], "files": ["README.md"], "more_files": true, "git_branch": "main"}}"#
        guard case .folders(let l) = try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8)) else { Issue.record("not folders"); return }
        #expect(l.files == ["README.md"])
        #expect(l.moreFiles)
        #expect(l.gitBranch == "main")
        // An older daemon without these fields still decodes.
        let old = #"{"type": "folders", "listing": {"path": "/a", "parent": null, "home": "/a", "entries": [], "recent": [], "agents": []}}"#
        guard case .folders(let o) = try JSONDecoder().decode(ServerMsg.self, from: Data(old.utf8)) else { Issue.record("not folders"); return }
        #expect(o.files.isEmpty && o.gitBranch == nil)
    }
}

@Suite struct AgentMessageTests {
    @Test func modelsAndSwitching() throws {
        let msg = try decode(ServerMsg.self, #"{"type":"models","session":"S","models":[{"id":"sonnet","label":"Sonnet","efforts":["low","high"]},{"id":"gemini-4-neon-low","label":"Gemini 4 Neon (Low)"}]}"#)
        guard case .models(_, let list) = msg else { Issue.record("\(msg)"); return }
        #expect(list.map(\.id) == ["sonnet", "gemini-4-neon-low"])
        #expect(list[1].efforts.isEmpty)
        #expect(list[0].matches("claude-sonnet-5-5"), "an alias matches the full name")
        #expect(!list[0].matches("claude-opus-5-5"))
        #expect(list[1].matches("gemini-4-neon-low") && !list[1].matches("gemini-4-neon-lower"))
        #expect(ModelText.short("claude-haiku-5-5") == "Haiku 5.5")

        let sent = try JSONSerialization.jsonObject(with: JSONEncoder().encode(ClientMsg.setModel(session: "S", model: "sonnet", effort: nil))) as! [String: Any]
        let cmd = sent["command"] as! [String: Any]
        #expect(cmd["type"] as? String == "set_model" && cmd["model"] as? String == "sonnet" && cmd["effort"] == nil)
    }

    @Test func commitRoundTrip() throws {
        let sent = String(data: try JSONEncoder().encode(ClientMsg.commit(session: "S", message: "Fix it", push: true)), encoding: .utf8)!
        let back = try JSONSerialization.jsonObject(with: Data(sent.utf8)) as! [String: Any]
        #expect(back["type"] as? String == "commit")
        #expect(back["message"] as? String == "Fix it")
        #expect(back["push"] as? Bool == true)

        let done = try decode(ServerMsg.self, #"{"type":"committed","session":"S","commit":"abc1234 Fix it","pushed":true}"#)
        guard case .committed(_, let c, let pushed) = done else { Issue.record("\(done)"); return }
        #expect(c == "abc1234 Fix it" && pushed)
        #expect(CommitText.result(commit: c, pushed: pushed) == "Committed abc1234 Fix it and pushed")

        let ch = try decode(ServerMsg.self, #"{"type":"changes","session":"S","diff":"","ahead":2}"#)
        guard case .changes(_, _, _, _, let ahead, nil) = ch else { Issue.record("\(ch)"); return }
        #expect(ahead == 2)
        let none = try decode(ServerMsg.self, #"{"type":"changes","session":"S","diff":""}"#)
        guard case .changes(_, _, _, _, nil, nil) = none else { Issue.record("no upstream: \(none)"); return }
    }

    @Test func agentMessagesAreRecognised() {
        let text = "Message from Claude (styrman), sent through Styrman:\n\nwhat does the parser do with tabs?\n\n(Reply as you normally would; your reply goes back to Claude.)"
        let m = AgentMessage(text)
        #expect(m?.sender == "Claude (styrman)")
        #expect(m?.agent == .claude)
        #expect(m?.body == "what does the parser do with tabs?")
        #expect(AgentMessage("just a normal prompt") == nil)
    }

    @Test func lanRouteNeedsAPrivateAddressAndAFingerprint() {
        let fp = String(repeating: "0f", count: 32)
        #expect(LanRoute(urls: ["wss://10.1.2.3:4720/v1/ws"], cert: fp) != nil)
        #expect(LanRoute(urls: ["wss://172.20.0.9:4720/v1/ws"], cert: fp) != nil)
        #expect(LanRoute(urls: ["wss://172.32.0.9:4720/v1/ws"], cert: fp) == nil)
        #expect(LanRoute(urls: ["wss://10.1.2.3:4720/v1/ws"], cert: nil) == nil)
        #expect(LanRoute(urls: ["wss://10.1.2.3:4720/v1/ws"], cert: fp.uppercased()) == nil)
        #expect(LanRoute(urls: ["wss://10.1.2.3:4720/v1/ws"], cert: "abc") == nil)
        #expect(LanPinner.fingerprint(Data("abc".utf8)) == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    }

    @Test func previewCarriesTheStatusLine() throws {
        let json = #"{"type":"preview","session":"s1","status":{"label":"Crunching…","elapsed_secs":1085,"tokens":"↓ 73.6k tokens","thinking":true}}"#
        guard case .preview(let sid, let text, let status?) = try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8)) else {
            Issue.record("no status"); return
        }
        #expect(sid == "s1" && text == nil)
        #expect(status.label == "Crunching…")
        #expect(status.detail() == "18m 5s · ↓ 73.6k tokens · thinking")
        #expect(status.detail(extra: 60) == "19m 5s · ↓ 73.6k tokens · thinking")
        #expect(WorkStatus(label: "Working", elapsedSecs: 3725, note: "running hooks").detail() == "running hooks · 1h 2m 5s")
        // An older daemon: no status.
        guard case .preview(_, _, nil) = try JSONDecoder().decode(ServerMsg.self, from: Data(#"{"type":"preview","session":"s1","text":"Hi"}"#.utf8)) else {
            Issue.record("status from nowhere"); return
        }
    }
}

@MainActor
struct StepsTests {
    func step(_ kind: ToolKind, _ status: ToolStatus = .completed) -> ToolItem {
        ToolItem(call: "c", tool: ToolInfo(name: "T", kind: kind, title: "t", input: .null, locations: nil),
                 status: status, output: nil)
    }

    @Test func aRunReadsLikeTheClaudeApp() {
        #expect(StepsRow.summary([step(.execute), step(.execute), step(.read), step(.execute, .failed)])
                == "Ran 3 commands, read a file (1 failed)")
        #expect(StepsRow.summary([step(.read), step(.read), step(.edit)]) == "Read 2 files, edited a file")
        #expect(StepsRow.summary([step(.search), step(.search)]) == "Searched 2 times")
    }

    @Test func thinkingShowsTheTimeInsteadOfTheWord() {
        let s = WorkStatus(label: "Brewing…", elapsedSecs: 20)
        #expect(WorkingRow.timeLine(s, extra: 0, thinkingFor: nil) == nil)
        var t = s; t.thinking = true
        #expect(WorkingRow.timeLine(t, extra: 2, thinkingFor: 1) == "22s · thinking…")
        #expect(WorkingRow.timeLine(t, extra: 6, thinkingFor: 9) == "26s · still thinking…")
        var d = s; d.note = "thought for 1s"
        #expect(WorkingRow.timeLine(d, extra: 2, thinkingFor: nil) == "22s · thought for 1s")
        #expect(WorkingRow.timeLine(nil, extra: 0, thinkingFor: nil) == nil)
    }
}

@MainActor
struct ShellHighlightTests {
    @Test func commandsAndStringsAreColoured() {
        let a = ShellHighlight.attributed("S=/tmp; tail -n 3 'a b' && rm x | head")
        func colour(of word: String) -> Color? {
            guard let r = a.range(of: word) else { return nil }
            return a[r].runs.first?.foregroundColor
        }
        #expect(String(a.characters) == "S=/tmp; tail -n 3 'a b' && rm x | head")
        #expect(colour(of: "tail") == ShellHighlight.command)
        #expect(colour(of: "rm") == ShellHighlight.command)
        #expect(colour(of: "head") == ShellHighlight.command)
        #expect(colour(of: "'a b'") == ShellHighlight.string)
        #expect(colour(of: "-n") == nil)
        #expect(colour(of: "S=/tmp") == nil)
    }
}

@MainActor
struct PeerNoteTests {
    @Test func notesBetweenAgentsAreRecognised() {
        let r = PeerNote("agy (styrman) replied: - **§710** — NOT YET")
        #expect(r == PeerNote(kind: .replied, agent: .antigravity, repo: "styrman", text: "- **§710** — NOT YET"))
        #expect(PeerNote("Asked Codex (reCORD): Review §705 (the plan)")?.text == "Review §705 (the plan)")
        #expect(PeerNote("Asked Codex (reCORD): Review §705")?.kind == .asked(started: false))
        #expect(PeerNote("Started Codex (my app) for this and asked: Check it")?.repo == "my app")
        #expect(PeerNote("No reply from Claude (reCORD) in time")?.kind == .noReply)
        #expect(PeerNote("A subagent reported back") == nil)
    }

    @Test func anAskIsOpenUntilItsReply() {
        let items: [TimelineItem] = [
            .notice(id: "1", text: "Asked Codex (reCORD): one", warning: false),
            .notice(id: "2", text: "Asked agy (styrman): two", warning: false),
            .notice(id: "3", text: "Codex (reCORD) replied: done", warning: false),
        ]
        #expect(PeerNote.openAsks(items) == ["2"])
    }
}

@MainActor
struct ExchangeTests {
    @Test func eachReplyPairsWithItsAsk() {
        let items: [TimelineItem] = [
            .notice(id: "1", text: "Asked Codex (reCORD): first?", warning: false),
            .notice(id: "2", text: "Asked agy (styrman): second?", warning: false),
            .notice(id: "3", text: "Codex (reCORD) replied: one", warning: false),
            .notice(id: "4", text: "Asked Codex (reCORD): again?", warning: false),
            .notice(id: "5", text: "No reply from agy (styrman) in time", warning: false),
        ]
        let x = PeerNote.exchanges(items)
        #expect(x == [PeerExchange(id: "3", askId: "1", agent: .codex, repo: "reCORD", question: "first?", answer: "one")])
        #expect(PeerNote.openAsks(items) == ["4"])
    }

    /// An old reply, cut at 400 characters, is found whole in the helper's conversation.
    @Test func aReplyCutShortIsFoundWhole() {
        let head = "The parser drops the last row when the file"
        let whole = head + " has no trailing newline. Fix in read_rows."
        let cut = head + "…"
        let other = "The unit test needs a second fixture to exercise a trailing newline."
        let otherCut = String(other.prefix(40)) + "…"
        let missing = "Nothing like it in there, not at all, no…"
        let helper: [TimelineItem] = [
            .assistant(id: "a", text: head + " is empty.", at: .now),
            .assistant(id: "b", text: "  " + whole + "\n", at: .now),
            .assistant(id: "c", text: other, at: .now),
            .assistant(id: "d", text: head, at: .now),
        ]
        #expect(PeerExchange.fullAnswers(for: [cut, otherCut, missing, whole, "short…"], in: helper)
                == [cut: whole, otherCut: other])
    }

    @Test func aLongAnswerFolds() {
        func x(_ answer: String) -> PeerExchange {
            PeerExchange(id: "r", askId: "a", agent: .codex, repo: "r", question: "q", answer: answer)
        }
        #expect(!x("Looks good. One nit in parse.rs.").folds)
        #expect(x(String(repeating: "word ", count: 40)).folds)
        #expect(x("1\n2\n3\n4\n5").folds, "five short lines")
    }

    private func s(_ id: String, _ agent: String = "codex", cwd: String = "/w/reCORD", helping: String? = nil,
                   updated: Int64 = 0, status: String = "waiting", accepts: Bool = true) -> SessionSummary {
        let h = helping.map { #","helper_of":"\#($0)""# } ?? ""
        let json = #"{"id":"\#(id)","agent":"\#(agent)","native_id":"\#(id)","cwd":"\#(cwd)","shared":true,"status":"\#(status)","created_ms":0,"updated_ms":\#(updated),"last_seq":0,"accepts_prompts":\#(accepts)\#(h)}"#
        return try! JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
    }

    /// The card's "Open" goes to the helper this session started, not another
    /// Codex that happens to be open in the same folder.
    @Test func theHelperIsTheOneThisSessionStarted() {
        let all = [s("P", "claude"), s("mine-old", helping: "P", updated: 1), s("mine", helping: "P", updated: 2),
                   s("users", updated: 9), s("elsewhere", cwd: "/w/other", helping: "P", updated: 9)]
        #expect(PeerNote.helper(.codex, repo: "reCORD", asker: "P", in: all)?.id == "mine")
        // Asked by id: whichever is still going there.
        let open = [s("P", "claude"), s("done", updated: 9, status: "done"), s("going", updated: 1)]
        #expect(PeerNote.helper(.codex, repo: "reCORD", asker: "P", in: open)?.id == "going")
        #expect(PeerNote.helper(.codex, repo: "reCORD", asker: "P", in: [s("P", "claude"), s("d", status: "done")])?.id == "d")
        #expect(PeerNote.helper(.antigravity, repo: "reCORD", asker: "P", in: all) == nil)
    }
}

@MainActor
struct AskAnotherTests {
    private func s(_ agent: String, status: String = "waiting", accepts: Bool = true) -> SessionSummary {
        let json = #"{"id":"x","agent":"\#(agent)","native_id":"x","cwd":"/r","shared":true,"status":"\#(status)","created_ms":0,"updated_ms":0,"last_seq":0,"accepts_prompts":\#(accepts)}"#
        return try! JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
    }

    @Test func offersTheOtherAgents() {
        #expect(AskAnother.agents(for: s("claude")) == [.codex, .antigravity])
        #expect(AskAnother.agents(for: s("antigravity")) == [.claude, .codex])
        #expect(AskAnother.agents(for: s("claude", accepts: false)).isEmpty, "read-only")
        #expect(AskAnother.agents(for: s("codex", status: "done")).isEmpty)
        #expect(AskAnother.agents(for: s("pty")).isEmpty, "a plain shell")
    }

    @Test func thePromptNamesTheCommand() {
        #expect(AskAnother.review(session: "01JQ9ABC12345678")
                == "Run `styr review 01JQ9ABC12345678` to review the changes using Styrman's review tiers, then tell me the findings, escalation reasons, cost and removals.")
        #expect(AskAnother.secondOpinion(.antigravity).hasPrefix("Ask agy (`styr ask agy`) for a second opinion"))
    }
}

@MainActor
struct SessionRowTests {
    @Test func shortTimes() {
        let now = Date(timeIntervalSince1970: 1_000_000)
        #expect(SessionCard.ago(now, now: now) == "now")
        #expect(SessionCard.ago(now.addingTimeInterval(-240), now: now) == "4m")
        #expect(SessionCard.ago(now.addingTimeInterval(-22 * 3600), now: now) == "22h")
        #expect(SessionCard.ago(now.addingTimeInterval(-3 * 86_400), now: now) == "3d")
    }

    @Test func aHelpersTitleIsItsQuestion() {
        #expect(SessionCard.topic("Message from Claude (reCORD), sent through Styrman:\n\nIs §704 fair?\n\n(Reply as you normally would; your reply goes back to Claude.)") == "Is §704 fair?")
        #expect(SessionCard.topic("Fix the\nparser") == "Fix the parser")
        #expect(SessionCard.topic("  ") == nil)
    }

    @Test func halfABoldPairIsDropped() {
        #expect(SessionCard.balanced("NOT YET.** Two issues") == "NOT YET. Two issues")
        #expect(SessionCard.balanced("a **bold** word") == "a **bold** word")
    }
}

@MainActor
struct SessionLineTests {
    private func s(_ id: String, helping: String? = nil, updated: Int64 = 0, status: String = "waiting") -> SessionSummary {
        let h = helping.map { #","helper_of":"\#($0)""# } ?? ""
        let json = #"{"id":"\#(id)","agent":"codex","native_id":"\#(id)","cwd":"/r","shared":true,"status":"\#(status)","created_ms":\#(updated),"updated_ms":\#(updated),"last_seq":0\#(h)}"#
        return try! JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
    }

    /// Past two, a session's older helpers fold into "N more".
    @Test func olderHelpersFold() {
        let items = [s("P"), s("h1", helping: "P", updated: 1), s("h2", helping: "P", updated: 3),
                     s("h3", helping: "P", updated: 2), s("h4", helping: "P", updated: 0), s("Q")]
        #expect(SessionLine.lines(items, open: []).map(\.id) == ["P", "h2", "h3", "more-P", "Q"])
        #expect(SessionLine.lines(items, open: ["P"]).map(\.id) == ["P", "h2", "h3", "h1", "h4", "less-P", "Q"])
        // Three is no fold: "1 more" would take the same room.
        #expect(SessionLine.lines(Array(items.prefix(4)), open: []).count == 4)
        // A helper whose session isn't here stands alone.
        let lone = SessionLine.lines([s("h1", helping: "X")], open: [])
        #expect(lone == [.session(s("h1", helping: "X"), parent: nil)])
    }

    /// A session's helpers can all be hidden, and its helper count stays for the toggle.
    @Test func helpersCanBeHidden() {
        let items = [s("P"), s("h1", helping: "P", updated: 1), s("h2", helping: "P", updated: 2), s("Q")]
        #expect(SessionLine.lines(items, open: [], shut: ["P"]).map(\.id) == ["P", "Q"])
        #expect(SessionLine.lines(items, open: ["P"], shut: ["P"]).map(\.id) == ["P", "Q"])
        #expect(SessionLine.lines(items, open: [], shut: ["Q"]).map(\.id) == ["P", "h2", "h1", "Q"])
        #expect(SessionLine.helpers(of: "P", in: items) == 2)
        #expect(SessionLine.helpers(of: "Q", in: items) == 0)
    }

    /// Working the whole list out at once gives each session the section it has alone.
    @Test func allSectionsAtOnceMatchEachOnItsOwn() {
        let lists = [
            [s("P"), s("w", helping: "P", status: "working"), s("r", helping: "P")],
            [s("P", status: "working"), s("a", helping: "P", status: "needs_approval"), s("Q")],
            [s("A", status: "done"), s("B", helping: "A"), s("C", helping: "B", status: "working")],
            [s("o", helping: "gone"), s("x", helping: "y"), s("y", helping: "x", status: "working")],
        ]
        for list in lists {
            let all = SessionSection.sections(list)
            #expect(list.map { all[$0.id] } == list.map { SessionSection.of($0, in: list) })
        }
    }

    @Test func titlesArePlain() {
        #expect(SessionCard.plain("**NOT YET.** Two `issues`") == "NOT YET. Two issues")
    }

    /// A session and its helpers are listed together, in the first section (working,
    /// needs you, done) any of them is in; an approval puts the card under Needs attention.
    @Test func helpersStayWithTheAgentThatAsked() {
        // Claude waits for you while its Codex helper works: one card, under Working.
        let waiting = [s("P"), s("w", helping: "P", status: "working"), s("r", helping: "P")]
        #expect(waiting.map { SessionSection.of($0, in: waiting) } == [.working, .working, .working])
        // Claude waits for you, its helper has answered: Needs attention.
        let answered = [s("P"), s("r", helping: "P")]
        #expect(answered.map { SessionSection.of($0, in: answered) } == [.needsYou, .needsYou])
        // Working, with a helper that answered: working.
        let working = [s("P", status: "working"), s("r", helping: "P")]
        #expect(working.map { SessionSection.of($0, in: working) } == [.working, .working])
        // A helper asking for approval brings its agent with it.
        let approval = [s("P", status: "working"), s("a", helping: "P", status: "needs_approval")]
        #expect(approval.map { SessionSection.of($0, in: approval) } == [.needsYou, .needsYou])
        // A helper's helper goes with the top of the chain.
        let chain = [s("A", status: "done"), s("B", helping: "A"), s("C", helping: "B", status: "working")]
        #expect(chain.map { SessionSection.of($0, in: chain) } == [.working, .working, .working])
        // A helper whose agent is gone, and your own waiting session.
        let orphan = [s("o", helping: "gone")]
        #expect(SessionSection.of(orphan[0], in: orphan) == .done)
        #expect(SessionSection.of(s("me"), in: orphan) == .needsYou, "your own waiting session")
        // Two that asked each other: each on its own, no endless loop.
        let cycle = [s("A", helping: "B", status: "working"), s("B", helping: "A")]
        #expect(SessionSection.of(cycle[0], in: cycle) == .working)
    }

    /// A helper's helper, and two sessions that asked each other, still show.
    @Test func noSessionVanishes() {
        let chain = [s("A"), s("B", helping: "A"), s("C", helping: "B")]
        #expect(Set(SessionLine.lines(chain, open: []).map(\.id)) == ["A", "B", "C"])
        let cycle = [s("A", helping: "B"), s("B", helping: "A"), s("Q")]
        let ids = SessionLine.lines(cycle, open: []).map(\.id)
        #expect(Set(ids) == ["A", "B", "Q"])
        #expect(ids.count == 3, "each once")
    }
}

struct FixesTests {
    /// The wheel is steered: it stays within a helmsman's reach and turns both ways,
    /// in swings of uneven length.
    @Test func theHelmIsSteeredBackAndForth() {
        let samples = stride(from: 0.0, to: 60, by: 0.05).map(WorkingHelm.angle(at:))
        #expect(samples.allSatisfy { abs($0) <= 75 })
        #expect(samples.max()! > 40 && samples.min()! < -40, "swings both ways")
        // Where it turns around: several, and not evenly spaced.
        var turns: [Int] = []
        for i in 1..<(samples.count - 1)
        where (samples[i] - samples[i - 1]) * (samples[i + 1] - samples[i]) < 0 {
            turns.append(i)
        }
        let gaps = zip(turns.dropFirst(), turns).map { $0 - $1 }
        #expect(turns.count > 20)
        #expect(Set(gaps).count > 3, "uneven swings")
    }

    /// While an agent writes, a fenced code block keeps its lines and its language
    /// tag doesn't leak into the text; an unclosed fence runs to the end.
    @Test func liveReplyKeepsCodeBlocks() {
        let text = "Done.\n\n```rust\nfn a() {\n    b()\n}\n```\nReady."
        #expect(ReplyText.fenceParts(text) == [.prose("Done.\n"), .code("fn a() {\n    b()\n}"), .prose("Ready.")])
        let shown = String(ReplyText.inline(text).characters)
        #expect(shown.contains("fn a() {\n    b()\n}"))
        #expect(!shown.contains("rust"))
        #expect(ReplyText.fenceParts("x\n```\nhalf") == [.prose("x"), .code("half")])
    }

    /// An agent's playful spinner verb becomes a sailing word, the same one each
    /// time; a real label stays; nothing gives "Under way…".
    @Test func spinnerWordsBecomeSailingWords() {
        let a = Seaway.label("Clauding…")
        #expect(Seaway.words.map { $0 + "…" }.contains(a))
        #expect(Seaway.label("Clauding…") == a, "stable")
        #expect(Seaway.words.map { $0 + "…" }.contains(Seaway.label("Sock-hopping…")))
        #expect(Seaway.label("Running the tests…") == "Running the tests…")
        #expect(Seaway.label(nil) == "Under way…")
        #expect(Seaway.label("  ") == "Under way…")
        let picks = Set(["Crunching…", "Forming…", "Clauding…", "Pondering…", "Brewing…", "Noodling…"].map(Seaway.label))
        #expect(picks.count >= 5, "different verbs, different words")
    }

    /// An option kind from a newer Mac doesn't hide the whole approval.
    @Test func anUnknownOptionKindStillDecodes() throws {
        let o = try JSONDecoder().decode(PermissionOption.self,
                                         from: Data(#"{"id":"x","kind":"allow_session","label":"Yes, this session"}"#.utf8))
        #expect(o.kind == .other)
        #expect(!o.kind.isAllow)
    }

    /// Attachments never share a name: they're saved side by side on the Mac.
    @Test func attachmentNamesAreUnique() {
        var list: [Styrman.Attachment] = []
        for _ in 0..<3 { list.append(Styrman.Attachment(name: Composer.unique("photo.jpg", in: list), data: Data(), isImage: true)) }
        #expect(list.map(\.name) == ["photo.jpg", "photo-2.jpg", "photo-3.jpg"])
        list.remove(at: 0)
        #expect(Composer.unique("photo.jpg", in: list) == "photo.jpg")
        let a = [Styrman.Attachment(name: "Shot.png", data: Data(), isImage: true)]
        #expect(Composer.unique("Shot.png", in: a) == "Shot-2.png")
        #expect(Composer.unique("notes", in: [Styrman.Attachment(name: "notes", data: Data(), isImage: false)]) == "notes-2")
    }

    @MainActor @Test func recordingAttachmentNamesAndSizeMessage() throws {
        let name = AttachmentMovie.recordingName
        let file = try AttachmentMovie(fileExtension: "mp4")
        let recording = Styrman.Attachment(name: name, movie: file, duration: 50)
        #expect(!recording.isImage)
        #expect(recording.duration == 50)
        #expect(Composer.unique(name, in: []) == "recording.mp4")
        #expect(Composer.unique(name, in: [recording]) == "recording-2.mp4")
        #expect(AttachmentMovie.maxRecordingBytes == 25 * 1024 * 1024)
        let failure = AttachmentMovie.ExportFailure.tooLarge(bytes: 50 * 1024 * 1024, duration: 100)
        #expect(failure.localizedDescription == "Video too long: max about 50 s. Trim it and try again.")
    }
}

struct UsagePaceTests {
    private func window(_ json: String) throws -> UsageWindow {
        try JSONDecoder().decode(UsageWindow.self, from: Data(json.utf8))
    }

    /// Karv's pace lines: reserve, over with a run-out time, on pace, rolling.
    @Test func paceReadsAsKarvWritesIt() throws {
        let now = Date(timeIntervalSince1970: 1_800_000_000)
        let under = try window(#"{"title":"5h","used_fraction":0.2,"resets_at_ms":1800003600000,"rolling":false,"pace":{"state":"under","reserve":0.11,"reserve_seconds":1920}}"#)
        #expect(UsageText.pace(under, now: now).text == "11% reserve · 32m")
        let over = try window(#"{"title":"Weekly","used_fraction":0.5,"resets_at_ms":1800400000000,"rolling":false,"pace":{"state":"over","reserve":-0.09,"reserve_seconds":-40000,"exhausts_at_ms":1800220000000}}"#)
        #expect(UsageText.pace(over, now: now).text == "9% over · out in 2d 13h")
        let rolling = try window(#"{"title":"5h","used_fraction":0.05,"resets_at_ms":1800001380000,"rolling":true}"#)
        #expect(UsageText.pace(rolling, now: now).text == "Rolling · frees up in 23m")
        // An older Karv: no pace, nothing said.
        let old = try window(#"{"title":"5h","used_fraction":0.2,"resets_at_ms":1800003600000,"rolling":false}"#)
        #expect(UsageText.pace(old, now: now).text.isEmpty)
        #expect(UsageText.percent(0.925) == "93%")
    }
}

@Suite struct SessionBranchProtocolTests {
    @Test func startAndReviewEncode() throws {
        let start = ClientMsg.startSession(agent: .claude, cwd: "/work/harbor", prompt: "Update docs", worktree: true)
        let startObject = try JSONSerialization.jsonObject(with: JSONEncoder().encode(start)) as! [String: Any]
        #expect(startObject["worktree"] as? Bool == true)
        let apply = ClientMsg.reviewSessionBranch(session: "S", action: .apply)
        let applyObject = try JSONSerialization.jsonObject(with: JSONEncoder().encode(apply)) as! [String: Any]
        #expect(applyObject["type"] as? String == "review_session_branch")
        #expect(applyObject["session"] as? String == "S")
        #expect(applyObject["action"] as? String == "apply")
    }

    @Test func summaryAndBranchReviewDecode() throws {
        let summary = """
        {"id":"S","agent":"claude","native_id":"n","shared":true,"status":"done",
         "created_ms":1,"updated_ms":2,"last_seq":3,"cwd":"/work/harbor/.git/styrman-worktrees/S",
         "own_branch":"styrman/claude-test","own_branch_repo":"/work/harbor"}
        """
        let session = try decode(SessionSummary.self, summary)
        #expect(session.ownBranch == "styrman/claude-test")
        #expect(session.repoName == "harbor")
        let branch = """
        {"session":"S","agent":"claude","repo":"/work/harbor","branch":"styrman/claude-test",
         "base":"main","commits":2,"ready":true,"checked":true,"checks":{"state":"passed","summary":"2 tests pass"}}
        """
        let snapshot = try decode(ServerMsg.self, #"{"type":"session_branches","branches":[\#(branch)]}"#)
        guard case .sessionBranches(let branches) = snapshot else { Issue.record("Expected session branches"); return }
        #expect(branches.first?.ready == true)
        #expect(branches.first?.checks?.summary == "2 tests pass")
        let reply = try decode(ServerMsg.self, #"{"type":"session_branch_reviewed","result":{"branch":\#(branch),"message":"Checked"}}"#)
        guard case .sessionBranchReviewed(let result) = reply else { Issue.record("Expected review result"); return }
        #expect(result.branch.base == "main")
        #expect(result.message == "Checked")
    }
}


@Test func urgentRequestIsTheEarliestRealDeadlineUnderAMinute() {
    let now = Date(timeIntervalSince1970: 1000)
    func id(_ c: [(identity: String, expiresAt: Date?)]) -> String? { WaitingRequest.urgentIdentity(c, now: now) }
    #expect(id([("a", now.addingTimeInterval(42)), ("b", now.addingTimeInterval(20))]) == "b")
    // 60 s or more away, already past, or no deadline at all: never urgent (age is not a deadline).
    #expect(id([("a", now.addingTimeInterval(60)), ("b", now.addingTimeInterval(-1)), ("c", nil)]) == nil)
    #expect(id([]) == nil)
    #expect(WaitingRequest.urgentLabel(expiresAt: now.addingTimeInterval(41.2), now: now) == "Review first · 42s left")
}

@MainActor @Test func commandDraftKeepsRecipientsWhoLeft() {
    #expect(CommandView.hasDraft("  hi \n"))
    #expect(!CommandView.hasDraft(" \n"))
    #expect(CommandView.recipients(picked: "a", also: ["c", "b"]) == ["a", "b", "c"])
    #expect(CommandView.departed(picked: "a", also: ["b", "c"], running: ["b"]) == ["a", "c"])
    #expect(CommandView.departed(picked: "a", also: [], running: ["a", "b"]).isEmpty)
    // A group send that reached only A keeps the draft for B (who left or was refused).
    #expect(CommandView.unsent(["a", "b"], delivered: ["a"]) == ["b"])
    #expect(CommandView.unsent(["a", "b"], delivered: ["a", "b"]).isEmpty)
}

@Test func waitingTimeFormatting() {
    let start = Date(timeIntervalSince1970: 100)
    #expect(WaitingRequest.elapsed(since: start, now: start.addingTimeInterval(-1)) == "0 sec")
    #expect(WaitingRequest.elapsed(since: start, now: start.addingTimeInterval(59)) == "59 sec")
    #expect(WaitingRequest.elapsed(since: start, now: start.addingTimeInterval(120)) == "2 min")
    #expect(WaitingRequest.elapsed(since: start, now: start.addingTimeInterval(3600)) == "1 hr")
}


@Test func waitingReminderThreshold() {
    let start = Date(timeIntervalSince1970: 100)
    #expect(!WaitingRequest.reminderDue(since: start, now: start.addingTimeInterval(179), minutes: 3))
    #expect(WaitingRequest.reminderDue(since: start, now: start.addingTimeInterval(180), minutes: 3))
    #expect(!WaitingRequest.reminderDue(since: start, now: start.addingTimeInterval(180), minutes: 5))
}

@MainActor @Test func waitingRequestsAreOrderedAndHiddenOnOwnSession() {
    let machines = DemoConnection.machines()
    let requests = WaitingRequest.all(in: machines)
    #expect(requests.count == 2)
    #expect(WaitingRequest.count(in: machines) == requests.count)
    #expect((requests.first?.since ?? .distantFuture) <= (requests.last?.since ?? .distantPast))
    #expect(WaitingRequest.oldestVisible(requests, showingSession: nil)?.session.id == requests.first?.session.id)
    // On a waiting session's own screen, the bar shows the next one instead.
    #expect(WaitingRequest.oldestVisible(requests, showingSession: requests.first?.session.id)?.session.id == requests.last?.session.id)
    #expect(WaitingRequest.oldestVisible(Array(requests.prefix(1)), showingSession: requests.first?.session.id) == nil)
}

@MainActor
private final class FreshDecisionPeer: LocalDaemon {
    let host = "fake fresh peer"
    var sent: [ClientMsg] = []
    func start(on connection: DaemonConnection) {}
    func send(_ message: ClientMsg, on connection: DaemonConnection) -> Bool {
        sent.append(message)
        return true
    }
    func request(_ path: String, query: [URLQueryItem], method: String, body: Data?,
                 on connection: DaemonConnection) throws -> (Data, Int) {
        (Data(), 404)
    }
}

@Suite @MainActor struct FreshDecisionFlowTests {
    @Test func decisionActionsAndMovedPromptReconcile() throws {
        let peer = FreshDecisionPeer()
        let conn = DaemonConnection(local: peer)
        let idle = try decode(SessionSummary.self, #"""
        {"id":"long","agent":"claude","native_id":"n","shared":true,"status":"waiting",
         "created_ms":1,"updated_ms":2,"last_seq":3,
         "long_session":{"cache":{"id":"offer","context_tokens":60000,"deadline_ms":120000}}}
        """#)
        conn.receiveLocal(.sessions([idle]))
        let tl = conn.timeline(for: idle.id)
        let promptID = tl.addPending("Finish the test")

        // These are the actions the conversation strip's buttons call.
        conn.decideCache(idle.id, offer: "offer", fresh: false)
        conn.decideCache(idle.id, offer: "offer", fresh: true)
        conn.freshSession(idle.id)
        #expect(peer.sent.contains {
            if case .decideCache("long", "offer", false) = $0 { return true }
            return false
        })
        #expect(peer.sent.contains {
            if case .decideCache("long", "offer", true) = $0 { return true }
            return false
        })
        #expect(peer.sent.contains {
            if case .freshSession("long") = $0 { return true }
            return false
        })
        #expect(tl.pending.count == 1, "a choice alone must not drop the held prompt")
        var ready = idle
        ready.longSession = try decode(LongSessionState.self, #"{"replacement":"new","replacement_ready":true,"moved_prompt_ids":["\#(promptID.uuidString)"]}"#)
        conn.receiveLocal(.sessionUpdated(ready))
        #expect(tl.pending.isEmpty)
        #expect(conn.session(idle.id)?.longSession?.replacementReady == true)
        #expect(peer.sent.allSatisfy {
            if case .confirmFresh = $0 { return false }
            return true
        }, "the original stays open until the explicit confirm action")
        conn.confirmFresh(idle.id, replacement: "new")
        #expect(peer.sent.contains {
            if case .confirmFresh("long", "new") = $0 { return true }
            return false
        })
    }
}

@Suite struct AutoHandoffTests {
    private func summary(_ extra: String = "", wrapper: Bool = true) throws -> SessionSummary {
        let json = #"{"id":"S","agent":"claude","native_id":"n","shared":true,"status":"waiting","created_ms":1,"updated_ms":2,"last_seq":3,"in_terminal_wrapper":\#(wrapper)\#(extra)}"#
        return try JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
    }

    @Test func defaultMessagesEncodeAndDecode() throws {
        let set = try JSONSerialization.jsonObject(with: JSONEncoder().encode(
            ClientMsg.setAutoFreshDefault(enabled: true))) as! [String: Any]
        #expect(set["type"] as? String == "set_auto_fresh_default")
        #expect(set["enabled"] as? Bool == true)
        let get = try JSONSerialization.jsonObject(with: JSONEncoder().encode(ClientMsg.getAutoFreshDefault)) as! [String: Any]
        #expect(get["type"] as? String == "get_auto_fresh_default")
        let msg = try JSONDecoder().decode(ServerMsg.self, from: Data(#"{"type":"auto_fresh_default","enabled":true,"context_percent":70,"can_edit":true}"#.utf8))
        guard case .autoFreshDefault(let enabled, let percent, let canEdit) = msg else { Issue.record("wrong case"); return }
        #expect(enabled)
        #expect(percent == 70)
        #expect(canEdit)
    }

    @Test func menuStateShowsEffectiveSettingAndLocksHelpers() throws {
        let own = AutoHandoffState.make(try summary(#","auto_fresh":true"#), contextPercent: 60)
        #expect(own.isOn && !own.locked && own.note == "at 60% context")
        let off = AutoHandoffState.make(try summary(), contextPercent: 60)
        #expect(!off.isOn && !off.locked)
        let helper = AutoHandoffState.make(try summary(#","auto_fresh_locked":true"#), contextPercent: 45)
        #expect(helper.isOn && helper.locked && !helper.canChange)
        #expect(helper.note == "Always on for helpers, at 45% context")
        // A same-folder reviewer answering an agent is not a helper.
        let reviewer = AutoHandoffState.make(try summary(#","helper_of":"L""#), contextPercent: 60)
        #expect(!reviewer.locked && !reviewer.isOn && reviewer.canChange)
        // Without the terminal wrapper the daemon can't hand off: say so, no switch.
        let bare = AutoHandoffState.make(try summary(wrapper: false), contextPercent: 60)
        #expect(bare.needsWrapper && !bare.canChange)
        #expect(bare.note.contains("terminal wrapper"))
    }
}

@Suite struct ScreenGlanceProtocolTests {
    @Test func requestEncodes() throws {
        let data = try JSONEncoder().encode(ClientMsg.requestScreenGlance(requestId: "g1"))
        let wire = try #require(try JSONSerialization.jsonObject(with: data) as? [String: String])
        #expect(wire == ["type": "request_screen_glance", "request_id": "g1"])
    }

    @Test func repliesDecode() throws {
        let good = try decode(ServerMsg.self, #"{"type":"screen_glance","request_id":"g1","ok":true,"image":"t"}"#)
        guard case .screenGlance(let id, let ok, let image, let error) = good else { Issue.record("wrong case"); return }
        #expect(id == "g1" && ok && image == "t" && error == nil)
        let refused = try decode(ServerMsg.self, #"{"type":"screen_glance","request_id":"g2","ok":false,"error":"no"}"#)
        guard case .screenGlance(_, let allowed, let none, let why) = refused else { Issue.record("wrong case"); return }
        #expect(!allowed && none == nil && why == "no")
    }

    @Test func doneMarksDecodeAndEncode() throws {
        let msg = try decode(ServerMsg.self, #"{"type":"done_marks","marks":[{"session":"S1","turn_ms":5000,"marked_ms":6000},{"session":"S2","turn_ms":7000},{"bad":1}]}"#)
        guard case .doneMarks(let marks) = msg else { Issue.record("wrong case"); return }
        #expect(marks.map(\.session) == ["S1", "S2"])
        #expect(marks[0].turnMs == 5000 && marks[0].markedMs == 6000 && marks[1].markedMs == 0)
        let mark = try JSONSerialization.jsonObject(with: JSONEncoder().encode(ClientMsg.markDone(session: "S1", turnMs: 5000))) as? [String: Any]
        #expect(mark?["type"] as? String == "mark_done" && mark?["session"] as? String == "S1" && mark?["turn_ms"] as? Int == 5000)
        let undo = try JSONSerialization.jsonObject(with: JSONEncoder().encode(ClientMsg.undoDone(session: "S1", turnMs: 5000))) as? [String: Any]
        #expect(undo?["type"] as? String == "undo_done" && undo?["turn_ms"] as? Int == 5000)
        let plain = try JSONSerialization.jsonObject(with: JSONEncoder().encode(ClientMsg.undoDone(session: "S1"))) as? [String: Any]
        #expect(plain?["turn_ms"] == nil)
        let ran = try JSONSerialization.jsonObject(with: JSONEncoder().encode(ClientMsg.markDone(session: "S1", turnMs: 5000, failedRun: "R9"))) as? [String: Any]
        #expect(ran?["failed_run"] as? String == "R9")
        let withRun = try decode(ServerMsg.self, #"{"type":"done_marks","marks":[{"session":"S1","turn_ms":1,"failed_run":"R9"}]}"#)
        guard case .doneMarks(let runs) = withRun else { Issue.record("wrong case"); return }
        #expect(runs[0].failedRun == "R9")
        let get = try JSONSerialization.jsonObject(with: JSONEncoder().encode(ClientMsg.getDone)) as? [String: Any]
        #expect(get?["type"] as? String == "get_done")
    }
}

struct QuietReportProtocolTests {
    @Test func quietReportDecodesAndDismissEncodes() throws {
        let frame = #"{"type":"quiet_report","report":{"id":"Q","host":"Mac","quiet_since_ms":1,"back_ms":2,"agents":[{"session":"S","agent":"claude","repo":"r","outcome":"died"}]}}"#
        let decoder = JSONDecoder()
        guard case .quietReport(let report?) = try decoder.decode(ServerMsg.self, from: Data(frame.utf8)) else {
            Issue.record("expected a quiet report")
            return
        }
        #expect(report.agents.first?.resumed == false)
        #expect(report.backMs == 2)
        guard case .quietReport(nil) = try decoder.decode(ServerMsg.self, from: Data(#"{"type":"quiet_report"}"#.utf8)) else {
            Issue.record("expected no report")
            return
        }
        let data = try JSONEncoder().encode(ClientMsg.dismissQuietReport(id: "Q"))
        #expect(try JSONSerialization.jsonObject(with: data) as? [String: String]
            == ["type": "dismiss_quiet_report", "id": "Q"])
    }

    @Test func recoveryReportDecodesAndItsActionsEncode() throws {
        let frame = #"{"type":"recovery","report":{"id":"R","host":"Mac","stop":"mac_crash","last_seen_ms":1,"at_ms":2,"sessions":[{"session":"S","agent":"codex","name":"Fix it","status":"working","repo":"/r","worktree":"/r/wt","branch":"topic","uncommitted":3,"last_commit":"abc Add","goal":"Make it fast","agent_gone":true,"suggestion":"resume","why":"resume the same conversation"},{"session":"T","agent":"claude","status":"needs_approval","agent_gone":false,"suggestion":"nothing","why":"its agent is still running","future_field":1}],"work":[{"id":"W","kind":"checks","label":"tests","command":"cargo test","was":"running"}]}}"#
        let decoder = JSONDecoder()
        guard case .recovery(let report?) = try decoder.decode(ServerMsg.self, from: Data(frame.utf8)) else {
            Issue.record("expected a recovery report")
            return
        }
        #expect(report.headline == "Mac restarted after a crash")
        #expect(report.sessions.map(\.canResume) == [true, false])
        #expect(report.sessions[0].uncommitted == 3)
        #expect(report.sessions[0].lastCommit == "abc Add")
        #expect(report.sessions[1].status == .needsApproval)
        #expect(report.work.first?.was == "running")
        #expect(report.leadTold == nil)
        guard case .recovery(nil) = try decoder.decode(ServerMsg.self, from: Data(#"{"type":"recovery"}"#.utf8)) else {
            Issue.record("expected no report")
            return
        }
        let dismiss = try JSONEncoder().encode(ClientMsg.dismissRecovery(id: "R"))
        #expect(try JSONSerialization.jsonObject(with: dismiss) as? [String: String]
            == ["type": "dismiss_recovery", "id": "R"])
        let resume = try JSONEncoder().encode(ClientMsg.resumeRecovered(session: "S"))
        #expect(try JSONSerialization.jsonObject(with: resume) as? [String: String]
            == ["type": "resume_recovered", "session": "S"])
    }

    @Test func macWatchDecodesAndEncodes() throws {
        let decoder = JSONDecoder()
        guard case .macWatch(let info) = try decoder.decode(ServerMsg.self, from: Data(#"{"type":"mac_watch","id":"A"}"#.utf8)) else {
            Issue.record("expected mac watch info")
            return
        }
        #expect(info == MacWatchInfo(id: "A", canPush: false, watches: [], watchers: []))
        let grant = #"{"type":"mac_watch_grant","grant":{"watcher":"B","watched":"A","token":"t","urls":["http://b:1"]}}"#
        guard case .macWatchGrant(let value) = try decoder.decode(ServerMsg.self, from: Data(grant.utf8)) else {
            Issue.record("expected a grant")
            return
        }
        let data = try JSONEncoder().encode(ClientMsg.addMacWatcher(value))
        let object = try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        #expect(object["type"] as? String == "add_mac_watcher")
        #expect((object["grant"] as? [String: Any])?["watched"] as? String == "A")
    }
}

@Suite struct GoalReportTests {
    private static let report = #"{"type":"goal_report","report_id":"r1","outcome":"Sign-in works again","bullets":["Fixed"],"goal_rev":1,"spent_cents":310,"limit_cents":1000,"decision":"Install it?","choices":["Install it","Not yet"],"after":{"file":"a-after.png","name":"after.png","mime":"image/png","bytes":7}}"#

    private func said(_ seq: UInt64, _ text: String) throws -> Event {
        try decode(Event.self, event(seq, #"{"type":"user_message","text":"\#(text)","origin":{"from":"terminal"}}"#))
    }

    @MainActor
    private func cards(_ timeline: SessionTimeline) -> [GoalReportItem] {
        timeline.items.compactMap { if case .goalReport(_, let card) = $0 { card } else { nil } }
    }

    @Test func decodes() throws {
        guard case .goalReport(let report) = try decode(EventKind.self, Self.report) else {
            Issue.record("wrong case")
            return
        }
        #expect(report.outcome == "Sign-in works again" && report.bullets == ["Fixed"])
        #expect(report.costLine == "$3.10 of $10.00")
        #expect(report.checks == nil && report.before == nil && report.after?.name == "after.png")
        guard case .goalReport(let bare) = try decode(EventKind.self, #"{"type":"goal_report","outcome":"Done"}"#) else {
            Issue.record("wrong case")
            return
        }
        #expect(bare.choices.isEmpty && bare.costLine == nil)
    }

    @MainActor
    @Test func onlyTheMacsAnswerOrANewerReportClosesTheDecision() throws {
        let timeline = SessionTimeline(sessionId: "S")
        timeline.apply([try decode(Event.self, event(1, Self.report))])
        timeline.apply([try said(2, "Not yet")])
        #expect(cards(timeline).map(\.offersChoices) == [true])
        let other = #"{"type":"goal_report_update","report_id":"old","closed":true}"#
        timeline.apply([try decode(Event.self, event(3, other))])
        #expect(cards(timeline).map(\.offersChoices) == [true])
        let answered = #"{"type":"goal_report_update","report_id":"r1","removals":2,"answer":"Not yet"}"#
        timeline.apply([try decode(Event.self, event(4, answered))])
        #expect(cards(timeline).map(\.answer) == ["Not yet"])
        #expect(cards(timeline).map(\.report.removals) == [2])
        timeline.apply([try decode(Event.self, event(5, Self.report))])
        let closed = #"{"type":"goal_report_update","report_id":"r1","closed":true}"#
        timeline.apply([try decode(Event.self, event(6, closed))])
        #expect(cards(timeline).map(\.offersChoices) == [false, false])
        #expect(cards(timeline).map(\.closed) == [false, true])
    }

    @Test func theAnswerNamesItsReport() throws {
        let sent = try JSONEncoder().encode(ClientMsg.answerGoalReport(session: "S", reportId: "r1", choice: "Not yet"))
        let json = try #require(try JSONSerialization.jsonObject(with: sent) as? [String: String])
        #expect(json == ["type": "answer_goal_report", "session": "S", "report_id": "r1", "choice": "Not yet"])
    }
}

@Suite struct LeadAnswerTests {
    private func summary(_ extra: String = "") throws -> SessionSummary {
        let json = #"{"id":"S","agent":"claude","native_id":"n","shared":true,"status":"waiting","created_ms":1,"updated_ms":2,"last_seq":3\#(extra)}"#
        return try JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
    }

    @Test func aHelpersSessionCarriesTheLeadsAnswerForTheRow() throws {
        #expect(try summary().leadAnswer == nil)
        let s = try summary(#","lead_answer":{"id":"a1","lead_name":"Kapten","question":"List or grid?","answer":"Use a grid","undo_until_ms":5}"#)
        let answer = try #require(s.leadAnswer)
        #expect(answer.id == "a1")
        #expect(answer.undoUntilMs == 5)
        #expect(LeadAnswerRow.line(answer) == "Kapten answered: Use a grid")
        // A malformed one hides the row, never the session.
        #expect(try summary(#","lead_answer":{"id":1}"#).leadAnswer == nil)
    }

    @Test func settingAndUndoMessagesEncodeAndDecode() throws {
        let set = try JSONSerialization.jsonObject(with: JSONEncoder().encode(
            ClientMsg.setLeadAnswers(enabled: true))) as! [String: Any]
        #expect(set["type"] as? String == "set_lead_answers")
        #expect(set["enabled"] as? Bool == true)
        let get = try JSONSerialization.jsonObject(with: JSONEncoder().encode(ClientMsg.getLeadAnswers)) as! [String: Any]
        #expect(get["type"] as? String == "get_lead_answers")
        let undo = try JSONSerialization.jsonObject(with: JSONEncoder().encode(
            ClientMsg.undoLeadAnswer(session: "S", id: "a1"))) as! [String: Any]
        #expect(undo["type"] as? String == "undo_lead_answer")
        #expect(undo["session"] as? String == "S")
        #expect(undo["id"] as? String == "a1")
        let msg = try JSONDecoder().decode(ServerMsg.self, from: Data(#"{"type":"lead_answers","enabled":true,"can_edit":true}"#.utf8))
        guard case .leadAnswers(let enabled, let canEdit) = msg else { Issue.record("wrong case"); return }
        #expect(enabled)
        #expect(canEdit)
    }
}
