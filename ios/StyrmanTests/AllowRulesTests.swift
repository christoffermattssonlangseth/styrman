import Foundation
import Testing
@testable import Styrman

/// Approvals that learn on the wire, and the offer's wording.
struct AllowRulesTests {
    private func decode(_ json: String) throws -> ServerMsg {
        try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8))
    }

    private func encode(_ msg: ClientMsg) throws -> [String: Any] {
        let data = try JSONEncoder().encode(msg)
        return try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
    }

    private let suggestionJSON = #"{"repo":"/Users/ana/work/styrman","repo_name":"styrman","kind":"execute","key":"cargo test","label":"`cargo test`","count":6}"#

    @Test func aSuggestionDecodesAndAsksInWords() throws {
        guard case .allowSuggestion(let session, let request, let s) =
            try decode(#"{"type":"allow_suggestion","session":"S","request":"R","suggestion":\#(suggestionJSON)}"#)
        else { Issue.record("not allow_suggestion"); return }
        #expect(session == "S" && request == "R")
        #expect(s.key == "cargo test" && s.repoName == "styrman" && s.count == 6)
        #expect(s.question == "You've allowed `cargo test` 6 times in styrman. Always allow it here?")
    }

    @Test func theSameOfferFromAnotherRequestIsOneOffer() throws {
        let data = Data(suggestionJSON.utf8)
        let a = try JSONDecoder().decode(AllowSuggestion.self, from: data)
        let b = AllowSuggestion(repo: a.repo, repoName: a.repoName, kind: a.kind, key: a.key, label: a.label, count: 7)
        #expect(a.identity == b.identity)
        let other = AllowSuggestion(repo: a.repo, repoName: a.repoName, kind: a.kind, key: "cargo build", label: "`cargo build`", count: 5)
        #expect(a.identity != other.identity)
    }

    @Test func rulesDecodeWithTheSwitch() throws {
        guard case .allowRules(let rules, let enabled) = try decode(#"""
            {"type":"allow_rules","enabled":false,"rules":[
              {"id":3,"repo":"/r/styrman","repo_name":"styrman","kind":"edit","key":"edit-in-repo","label":"edits inside styrman","created_ms":1},
              {"id":4,"repo":"/r/styrman","repo_name":"styrman","kind":"execute","key":"cargo test","label":"cargo test","created_ms":2,"worktrees":true},
              {"id":"broken"}]}
            """#)
        else { Issue.record("not allow_rules"); return }
        #expect(!enabled)
        #expect(rules.map(\.id) == [3, 4])
        #expect(rules.map(\.worktrees) == [false, true])
        #expect(rules.map(\.supportsWorktrees) == [false, true])
        #expect(rules.first?.label == "edits inside styrman")
    }

    @Test func messagesToTheMac() throws {
        let add = try encode(.addAllowRule(repo: "/r", kind: "execute", key: "cargo test"))
        #expect(add["type"] as? String == "add_allow_rule")
        #expect(add["repo"] as? String == "/r" && add["kind"] as? String == "execute" && add["key"] as? String == "cargo test")
        #expect(add["worktrees"] == nil)
        let addWithWorktrees = try encode(.addAllowRule(repo: "/r", kind: "execute", key: "cargo test", worktrees: true))
        #expect(addWithWorktrees["worktrees"] as? Bool == true)
        let toggle = try encode(.setAllowRuleWorktrees(id: 9, on: false))
        #expect(toggle["type"] as? String == "set_allow_rule_worktrees")
        #expect(toggle["id"] as? Int == 9 && toggle["on"] as? Bool == false)
        let del = try encode(.deleteAllowRule(id: 9))
        #expect(del["type"] as? String == "delete_allow_rule" && del["id"] as? Int == 9)
        #expect(try encode(.snoozeAllowSuggestion(repo: "/r", kind: "execute", key: "k"))["type"] as? String == "snooze_allow_suggestion")
        let off = try encode(.setLearnApprovals(on: false))
        #expect(off["type"] as? String == "set_learn_approvals" && off["on"] as? Bool == false)
        #expect(try encode(.getAllowRules)["type"] as? String == "get_allow_rules")
    }
}
