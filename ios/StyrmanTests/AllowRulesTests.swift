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

    // MARK: "Always for this repo" and saved answers

    @Test func anOfferSaysWhatAlwaysForThisRepoWouldDo() throws {
        guard case .alwaysOffer(let session, let request, let offer) = try decode(#"""
            {"type":"always_offer","session":"S","request":"R",
             "rule":{"repo":"/r/styrman","repo_name":"styrman","kind":"execute","key":"cargo test","label":"`cargo test`","worktrees":true}}
            """#)
        else { Issue.record("not always_offer"); return }
        #expect(session == "S" && request == "R")
        #expect(offer.rule?.key == "cargo test" && offer.rule?.worktrees == true)
        #expect(!offer.answer)

        guard case .alwaysOffer(_, _, let question) =
            try decode(#"{"type":"always_offer","session":"S","request":"Q","answer":true,"repo_name":"styrman"}"#)
        else { Issue.record("not always_offer"); return }
        #expect(question.answer && question.rule == nil && question.repoName == "styrman")

        // Nothing to offer (a risky command, a question about pushing): just the request.
        guard case .alwaysOffer(_, _, let none) = try decode(#"{"type":"always_offer","session":"S","request":"N"}"#)
        else { Issue.record("not always_offer"); return }
        #expect(none == AlwaysOffer())
    }

    @Test func savedAnswersDecodeAndSkipBrokenOnes() throws {
        guard case .savedAnswers(let answers, _) = try decode(#"""
            {"type":"saved_answers","answers":[
              {"id":4,"repo":"/r/styrman","repo_name":"styrman","question":"Which test runner?","answer":"nextest","created_ms":9},
              {"id":"broken"}]}
            """#)
        else { Issue.record("not saved_answers"); return }
        #expect(answers.map(\.id) == [4])
        #expect(answers.first?.question == "Which test runner?" && answers.first?.answer == "nextest")
        #expect(answers.first?.repoName == "styrman")
    }

    @Test func savedAnswerMessagesToTheMac() throws {
        let offer = try encode(.getAlwaysOffer(session: "S", request: "R"))
        #expect(offer["type"] as? String == "get_always_offer")
        #expect(offer["session"] as? String == "S" && offer["request"] as? String == "R")
        let first = try encode(.getSavedAnswers(before: nil))
        #expect(first["type"] as? String == "get_saved_answers" && first["before"] == nil)
        #expect(try encode(.getSavedAnswers(before: 7))["before"] as? Int == 7)
        let keep = try encode(.answerAlways(session: "S", request: "R", option: #"answer:{"Which?":"A"}"#, picked: ["Which?"]))
        #expect(keep["type"] as? String == "answer_always")
        #expect(keep["session"] as? String == "S" && keep["request"] as? String == "R")
        #expect(keep["option"] as? String == #"answer:{"Which?":"A"}"#)
        #expect(keep["picked"] as? [String] == ["Which?"])
        // An approval: the allow-once option, nothing picked.
        let allow = try encode(.answerAlways(session: "S", request: "R", option: "allow", picked: []))
        #expect(allow["option"] as? String == "allow" && allow["picked"] == nil)
        let forget = try encode(.forgetSavedAnswer(id: 4))
        #expect(forget["type"] as? String == "forget_saved_answer" && forget["id"] as? Int == 4)
        let undo = try encode(.undoSavedAnswer(session: "S", request: "R"))
        #expect(undo["type"] as? String == "undo_saved_answer")
        #expect(undo["session"] as? String == "S" && undo["request"] as? String == "R")
    }

    @Test func onlyPicksAmongTheOptionsCanBeKept() {
        let q = AgentQuestion(question: "Which checks?", header: nil, multiSelect: true, options: [
            .init(label: "Format", description: nil),
            .init(label: "Lint", description: nil),
            .init(label: "Tests, in CI", description: nil),
        ])
        let other = AgentQuestion(question: "Which runner?", header: nil, multiSelect: false, options: [
            .init(label: "Cargo test", description: nil),
            .init(label: "Nextest", description: nil),
        ])
        let both = [q, other]
        #expect(AgentQuestion.pickedOnly(both, picked: [0: [0, 2], 1: [1]], typed: [:]) == ["Which checks?", "Which runner?"])
        // Typed, even the very text of an option, is not a pick; nor is a pick with more typed.
        #expect(AgentQuestion.pickedOnly(both, picked: [:], typed: [1: "Nextest"]).isEmpty)
        #expect(AgentQuestion.pickedOnly(both, picked: [0: [1], 1: [0]], typed: [0: " and docs "]) == ["Which runner?"])
        #expect(AgentQuestion.pickedOnly(both, picked: [0: [9]], typed: [1: "  "]).isEmpty)
    }

    @Test func savedAnswersComeInPagesAndGoWhenTheMacSaysSo() throws {
        guard case .savedAnswers(let page, let next) = try decode(#"""
            {"type":"saved_answers","next":4,"answers":[
              {"id":5,"repo":"/r/styrman","repo_name":"styrman","question":"Which?","answer":"A","created_ms":1}]}
            """#)
        else { Issue.record("not saved_answers"); return }
        #expect(page.map(\.id) == [5] && next == 4)
        guard case .savedAnswers(_, let last) = try decode(#"{"type":"saved_answers","answers":[]}"#)
        else { Issue.record("not saved_answers"); return }
        #expect(last == nil)
        guard case .savedAnswersForgotten(let ids, let request) =
            try decode(#"{"type":"saved_answers_forgotten","ids":[5],"request":"R"}"#)
        else { Issue.record("not saved_answers_forgotten"); return }
        #expect(ids == [5] && request == "R")
        guard case .savedAnswersForgotten(_, let none) = try decode(#"{"type":"saved_answers_forgotten","ids":[5]}"#)
        else { Issue.record("not saved_answers_forgotten"); return }
        #expect(none == nil)
    }

    @Test func aSavedAnswerDecisionIsRecognisedAndOpensSavedAnswers() throws {
        let json = #"""
            {"kind":"saved_answer","text":"Answered from your earlier choice","scope":"repo","scope_name":"styrman",
             "change_at":"Settings › Notes & rules › Saved answers","changed_by":"the Mac owner","destination":"saved_answers"}
            """#
        let decision = try JSONDecoder().decode(PermissionDecision.self, from: Data(json.utf8))
        #expect(decision.isSavedAnswer)
        #expect(decision.destination == .savedAnswers)
        let learned = try JSONDecoder().decode(PermissionDecision.self, from: Data(json.replacingOccurrences(of: "saved_answer\"", with: "learned_approval\"").utf8))
        #expect(!learned.isSavedAnswer)
    }
}
