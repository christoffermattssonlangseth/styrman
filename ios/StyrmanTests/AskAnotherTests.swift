import Foundation
import Testing
@testable import Styrman

@Suite struct AskAnotherPeersTests {
    private func session(
        _ id: String,
        agent: String = "claude",
        cwd: String? = "/Users/me/work/styrman",
        name: String? = nil,
        title: String? = nil,
        shared: Bool = true,
        status: String = "waiting",
        acceptsPrompts: Bool = true,
        helperOf: String? = nil,
        updatedMs: Int64 = 1_000
    ) throws -> SessionSummary {
        var fields: [String] = [
            #""id":"\#(id)""#,
            #""agent":"\#(agent)""#,
            #""native_id":"n-\#(id)""#,
            #""shared":\#(shared)"#,
            #""status":"\#(status)""#,
            #""created_ms":500"#,
            #""updated_ms":\#(updatedMs)"#,
            #""last_seq":1"#,
            #""accepts_prompts":\#(acceptsPrompts)"#,
        ]
        if let cwd { fields.append(#""cwd":"\#(cwd)""#) }
        if let name { fields.append(#""name":"\#(name)""#) }
        if let title { fields.append(#""title":"\#(title)""#) }
        if let helperOf { fields.append(#""helper_of":"\#(helperOf)""#) }
        let json = "{\(fields.joined(separator: ","))}"
        return try JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
    }

    @Test func othersFiltersOutSelfSameRepoDoneHelpersParentUnsharedAndNonAccepting() throws {
        let parent = try session("parent", cwd: "/Users/me/work/parent-repo")
        let me = try session("me", cwd: "/Users/me/work/styrman", helperOf: "parent")
        let sameRepo = try session("same", cwd: "/Users/me/work/styrman/")
        let myHelper = try session("helper", cwd: "/Users/me/work/other", helperOf: "me")
        let done = try session("done", cwd: "/Users/me/work/alpha", status: "done")
        let unshared = try session("unshared", cwd: "/Users/me/work/beta", shared: false)
        let mute = try session("mute", cwd: "/Users/me/work/gamma", acceptsPrompts: false)
        let noCwd = try session("nocwd", cwd: nil)
        let valid1 = try session("v1", agent: "codex", cwd: "/Users/me/work/HagaViewer", updatedMs: 2_000)
        let valid2 = try session("v2", agent: "claude", cwd: "/Users/me/work/LiftLog", updatedMs: 3_000)

        let all = [parent, me, sameRepo, myHelper, done, unshared, mute, noCwd, valid2, valid1]
        let result = AskAnother.others(for: me, in: all)
        #expect(result.map(\.id) == ["v1", "v2"])

        // Empty when the asking session itself can't take a message.
        let doneMe = try session("me", status: "done")
        let muteMe = try session("me", acceptsPrompts: false)
        let ptyMe = try session("me", agent: "pty")
        #expect(AskAnother.others(for: doneMe, in: all).isEmpty)
        #expect(AskAnother.others(for: muteMe, in: all).isEmpty)
        #expect(AskAnother.others(for: ptyMe, in: all).isEmpty)
    }

    @Test func othersOrdersByRepoNameThenMostRecentAndCapsAtMaxPeers() throws {
        let me = try session("me", cwd: "/Users/me/work/styrman")
        var peers: [SessionSummary] = [
            try session("b-old", cwd: "/Users/me/work/Bravo", updatedMs: 1_000),
            try session("b-new", cwd: "/Users/me/work/Bravo", updatedMs: 5_000),
            try session("a1", cwd: "/Users/me/work/alpha", updatedMs: 2_000),
        ]
        for i in 1...10 {
            peers.append(try session("z-\(i)", cwd: "/Users/me/work/z-\(String(format: "%02d", i))", updatedMs: Int64(i * 100)))
        }

        let result = AskAnother.others(for: me, in: [me] + peers)
        #expect(result.count == AskAnother.maxPeers)
        #expect(Array(result.prefix(3).map(\.id)) == ["a1", "b-new", "b-old"])
    }

    @Test func peerPromptsNameAgentRepoAndExactStyrAskCommand() throws {
        let peer = try session(
            "01JQ9ABC12345678",
            agent: "claude",
            cwd: "/Users/me/work/HagaViewer",
            name: "Viewer polish"
        )

        #expect(AskAnother.repo(of: peer) == "HagaViewer")
        #expect(AskAnother.subtitle(of: peer) == "Viewer polish")

        #expect(
            AskAnother.secondOpinion(from: peer)
                == "I'm asking you to consult the Claude agent in HagaViewer (`styr ask 01JQ9ABC12345678`): get its second opinion on what you just did or proposed. Give it the context it needs (it can't see our conversation), then tell me what it says."
        )
        #expect(
            AskAnother.askPrefix(peer)
                == "Ask the Claude agent in HagaViewer (`styr ask 01JQ9ABC12345678`), since I'm asking you to: "
        )
        #expect(
            AskAnother.review(with: peer)
                == "I'm asking you to consult the Claude agent in HagaViewer (`styr ask 01JQ9ABC12345678`): have it review the uncommitted changes, then tell me what it says."
        )

        // Subtitle omitted when it duplicates the repo name.
        let sameTitle = try session("s2", cwd: "/Users/me/work/HagaViewer", title: "hagaviewer")
        #expect(AskAnother.subtitle(of: sameTitle) == nil)
    }

    @Test func askKeepsAHalfTypedQuestion() {
        let prefix = "Ask the Claude agent in Pictor (`styr ask X`), since I'm asking you to: "
        #expect(AskAnother.prefilled(prefix, draft: "") == prefix)
        #expect(AskAnother.prefilled(prefix, draft: "  ") == prefix)
        #expect(AskAnother.prefilled(prefix, draft: "how big are the scans?") == prefix + "how big are the scans?")
        // Tapping Ask… twice doesn't add the address twice.
        let once = prefix + "how big?"
        #expect(AskAnother.prefilled(prefix, draft: once) == once)
    }
}
