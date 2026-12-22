import XCTest
@testable import Styrman

final class LaunchGuardTests: XCTestCase {
    private var defaults: UserDefaults!
    private let suite = "LaunchGuardTests"

    override func setUp() {
        defaults = UserDefaults(suiteName: suite)
        defaults.removePersistentDomain(forName: suite)
    }

    override func tearDown() { defaults.removePersistentDomain(forName: suite) }

    /// One process: true if it opens the safe screen.
    private func launch(_ then: (inout LaunchGuard) -> Void = { _ in }) -> Bool {
        var launches = LaunchGuard(defaults: defaults)
        let safe = launches.begin()
        then(&launches)
        return safe
    }

    func testTwoFailedLaunchesInARowOpenTheSafeScreen() {
        XCTAssertFalse(launch())
        XCTAssertFalse(launch())
        XCTAssertTrue(launch())
        XCTAssertTrue(launch(), "it stays until the full app has stayed up")
    }

    func testALaunchThatStaysUpStartsOver() {
        XCTAssertFalse(launch())
        XCTAssertFalse(launch { $0.stayedUp() })
        XCTAssertFalse(launch())
        XCTAssertFalse(launch())
        XCTAssertTrue(launch())
    }

    func testLeavingEarlyOrTheHomeScreenActionIsNotAFailure() {
        XCTAssertFalse(launch())
        for _ in 0..<5 { XCTAssertFalse(launch { $0.discard() }) }
        XCTAssertFalse(launch(), "the earlier failure is still counted, only that one")
        XCTAssertTrue(launch { $0.discard() })
        XCTAssertTrue(launch(), "opening the safe screen changes nothing")
    }

    func testTryingTheFullAppAndStayingUpClears() {
        _ = launch()
        _ = launch()
        XCTAssertTrue(launch { $0.stayedUp() })
        XCTAssertFalse(launch())
    }
}

final class SafeSnapshotTests: XCTestCase {
    func testDecodesWhatTheMacSends() throws {
        let json = """
        {"sessions":[{"id":"s1","agent":"Claude","repo":"repo","name":null,"status":"needs_approval",
          "accepts_prompts":true,"requests":[
            {"id":"r1","text":"rm -rf build","detail":"{}","options":[
              {"id":"allow","kind":"allow_once","label":"Allow"},{"id":"deny","kind":"reject_once","label":"Deny"}]},
            {"id":"r2","text":"Question","options":[],"questions":[
              {"question":"Which?","header":"Pick","multiSelect":true,"options":[{"label":"A"},{"label":"B","description":"bee"}]}]}]},
         {"id":"s2","agent":"Codex","repo":"other","status":"something_new","accepts_prompts":false,"requests":[],"extra":1}]}
        """
        let snapshot = try JSONDecoder().decode(SafeSnapshot.self, from: Data(json.utf8))
        XCTAssertEqual(snapshot.sessions.map(\.id), ["s1", "s2"])
        let first = snapshot.sessions[0]
        XCTAssertEqual(first.statusText, "Needs you")
        XCTAssertEqual(first.title, "repo · Claude")
        XCTAssertTrue(first.acceptsPrompts)
        XCTAssertEqual(first.requests[0].offered.map(\.id), ["allow", "deny"])
        XCTAssertEqual(first.requests[1].questions?.first?.options.map(\.label), ["A", "B"])
        XCTAssertEqual(snapshot.sessions[1].statusText, "Something New")
    }

    func testWhatIsCutShortCanOnlyBeDenied() throws {
        let json = """
        {"id":"r","text":"Write big","detail":"{","truncated":true,"options":[
          {"id":"allow","kind":"allow_once","label":"Allow"},{"id":"always","kind":"allow_always","label":"Always"},
          {"id":"deny","kind":"reject_once","label":"Deny"}]}
        """
        let request = try JSONDecoder().decode(SafeSnapshot.Request.self, from: Data(json.utf8))
        XCTAssertEqual(request.offered.map(\.id), ["deny"])
    }

    func testAnswersNeedEveryQuestion() throws {
        let questions = try JSONDecoder().decode([QuickAnswer.Question].self, from: Data("""
        [{"question":"One?","options":[{"label":"A"},{"label":"B"}]},
         {"question":"Many?","multiSelect":true,"options":[{"label":"C"},{"label":"D"}]}]
        """.utf8))
        var answers = SafeAnswers()
        answers.toggle(0, 0, multi: false)
        XCTAssertNil(answers.option(for: questions))
        answers.toggle(0, 1, multi: false)
        answers.toggle(1, 1, multi: true)
        answers.toggle(1, 0, multi: true)
        answers.typed[1] = " own "
        XCTAssertEqual(answers.option(for: questions), #"answer:{"Many?":"C, D, own","One?":"B"}"#)
    }

    @MainActor
    func testAnUnreachableMacOffersNothingStale() async {
        final class Down: @unchecked Sendable { var down = false }
        let mac = Down()
        var backend = SafeBackend.sample()
        let sample = backend.snapshot
        backend.snapshot = { c in
            if mac.down { throw URLError(.cannotConnectToHost) }
            return try await sample(c)
        }
        let model = SafeModel(backend: backend)
        await model.refresh()
        XCTAssertEqual(model.machines.first?.sessions.first?.requests.map(\.id), ["r1"])
        mac.down = true
        await model.refresh()
        XCTAssertEqual(model.machines.first?.sessions, [])
        XCTAssertNotNil(model.machines.first?.problem)
    }
}
