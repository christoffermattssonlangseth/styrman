import XCTest
@testable import Styrman

/// The phone's side of the Apple Watch app: what it lists and what it sends for it.
final class WatchRelayTests: XCTestCase {
    private typealias Session = SafeSnapshot.Session
    private typealias Request = SafeSnapshot.Request
    private typealias Option = SafeSnapshot.Option

    private static func mac(_ id: String) -> Credentials {
        Credentials(wsURL: URL(string: "ws://\(id).example.ts.net:7878/v1/ws")!, token: "t", deviceId: id, host: id)
    }

    private static let allowDeny = [Option(id: "a1", kind: "allow_once", label: "Yes"),
                                    Option(id: "aa", kind: "allow_always", label: "Always"),
                                    Option(id: "d1", kind: "reject_once", label: "No")]

    private static func approval(_ id: String, text: String = "rm -rf build", truncated: Bool? = nil,
                                 options: [Option] = allowDeny) -> Request {
        Request(id: id, text: text, detail: nil, truncated: truncated, options: options, questions: nil)
    }

    private static func session(_ id: String, status: String, prompts: Bool = true, agent: String = "Claude",
                                requests: [Request] = []) -> Session {
        Session(id: id, agent: agent, repo: "repo-\(id)", name: "name \(id)", status: status,
                acceptsPrompts: prompts, requests: requests)
    }

    /// A fake Mac per credential; records what is sent.
    private final class Fake: @unchecked Sendable {
        private let lock = NSLock()
        var machines: [Credentials] = [WatchRelayTests.mac("m1")]
        var snapshots: [String: SafeSnapshot] = [:]
        var down: Set<String> = []
        var answerError: (any Error)?
        var reply: String?
        private(set) var answers: [String] = []
        private(set) var prompts: [String] = []

        func locked<T>(_ body: () throws -> T) rethrows -> T { lock.lock(); defer { lock.unlock() }; return try body() }

        var backend: SafeBackend {
            SafeBackend(
                machines: { self.locked { self.machines } },
                snapshot: { c in
                    try self.locked {
                        if self.down.contains(c.deviceId) { throw URLError(.timedOut) }
                        return self.snapshots[c.deviceId] ?? SafeSnapshot(sessions: [])
                    }
                },
                lastReply: { _, _ in self.locked { self.reply } },
                answer: { c, session, request, option in
                    try self.locked {
                        if let e = self.answerError { throw e }
                        self.answers.append("\(c.deviceId)/\(session)/\(request)/\(option)")
                    }
                },
                prompt: { c, session, text in self.locked { self.prompts.append("\(c.deviceId)/\(session)/\(text)") } })
        }
    }

    private func core(_ fake: Fake) -> WatchRelayCore {
        WatchRelayCore(backend: fake.backend, now: { Date(timeIntervalSince1970: 1000) })
    }

    // MARK: The list

    func testListsApprovalsFirstThenErrorsThenYourTurn() async {
        let fake = Fake()
        fake.snapshots["m1"] = SafeSnapshot(sessions: [
            Self.session("s0", status: "waiting"),
            Self.session("s1", status: "needs_approval", agent: "Codex", requests: [Self.approval("r1")]),
            Self.session("s2", status: "working"),
            Self.session("s3", status: "error", prompts: false),
            Self.session("s4", status: "done"),
        ])
        let payload = await core(fake).payload()
        XCTAssertEqual(payload.items.map(\.session), ["s1", "s3", "s0"])
        XCTAssertEqual(payload.items.map(\.kind), [.approval, .error, .yourTurn])
        XCTAssertEqual(payload.count, 3)
        XCTAssertEqual(payload.atMs, 1_000_000)
        let first = payload.items[0]
        XCTAssertEqual(first.machine, "m1")
        XCTAssertEqual(first.request, "r1")
        XCTAssertEqual(first.agent, "Codex")
        XCTAssertEqual(first.line, "rm -rf build")
        XCTAssertEqual(first.allow, WatchItem.Option(id: "a1", label: "Allow"), "allow once, never always")
        XCTAssertEqual(first.deny, WatchItem.Option(id: "d1", label: "Deny"))
        XCTAssertEqual(first.title, "name s1")
        XCTAssertFalse(payload.items[1].acceptsPrompts)
    }

    func testWhatCanNotBeReadInFullCanOnlyBeDenied() {
        let long = String(repeating: "x", count: WatchRelayCore.textChars + 1)
        let snapshot = SafeSnapshot(sessions: [Self.session("s", status: "needs_approval", requests: [
            Self.approval("cut", truncated: true),
            Self.approval("long", text: long),
            Self.approval("fits", text: String(repeating: "y", count: WatchRelayCore.textChars)),
        ])])
        let items = WatchRelayCore.items(on: "m1", snapshot)
        XCTAssertNil(items[0].allow, "the Mac cut it short")
        XCTAssertNil(items[1].allow, "the watch would cut it short")
        XCTAssertEqual(items[1].text?.count, WatchRelayCore.textChars)
        XCTAssertEqual(items[0].deny?.id, "d1")
        XCTAssertEqual(items[1].deny?.id, "d1")
        XCTAssertEqual(items[2].allow?.id, "a1")
        XCTAssertLessThanOrEqual(items[1].line.count, WatchRelayCore.lineChars)
    }

    func testOnlyAnAlwaysAllowSaysSo() {
        let snapshot = SafeSnapshot(sessions: [Self.session("s", status: "needs_approval", requests: [
            Self.approval("r", options: [Option(id: "aa", kind: "allow_always", label: "Trust"),
                                         Option(id: "dd", kind: "reject_always", label: "No")]),
        ])])
        let item = WatchRelayCore.items(on: "m1", snapshot)[0]
        XCTAssertEqual(item.allow, WatchItem.Option(id: "aa", label: "Allow always"))
        XCTAssertEqual(item.deny?.id, "dd")
    }

    func testQuestionsAreShownButAnsweredOnThePhone() {
        let question = QuickAnswer.Question(question: "Which branch?\nPick one", header: nil, multiSelect: nil,
                                            options: [.init(label: "main", description: nil)])
        let snapshot = SafeSnapshot(sessions: [Self.session("s", status: "needs_approval", requests: [
            Request(id: "q", text: "Question", detail: nil, truncated: nil, options: [], questions: [question]),
            Request(id: "unreadable-s", text: "It is asking something that can't be shown here.", detail: nil,
                    truncated: nil, options: [], questions: nil),
        ])])
        let items = WatchRelayCore.items(on: "m1", snapshot)
        XCTAssertEqual(items.map(\.kind), [.question, .question])
        XCTAssertEqual(items[0].line, "Which branch?")
        XCTAssertNil(items[0].allow)
        XCTAssertNil(items[1].deny)
    }

    func testAMacThatCanNotBeReachedIsNamedAndOffersNothing() async {
        let fake = Fake()
        fake.machines = [Self.mac("m1"), Self.mac("m2")]
        fake.down = ["m1"]
        fake.snapshots["m1"] = SafeSnapshot(sessions: [Self.session("old", status: "needs_approval",
                                                                    requests: [Self.approval("r")])])
        fake.snapshots["m2"] = SafeSnapshot(sessions: [Self.session("s2", status: "waiting")])
        let payload = await core(fake).payload()
        XCTAssertEqual(payload.items.map(\.session), ["s2"])
        XCTAssertEqual(payload.unreachable, ["m1"])
        XCTAssertFalse(payload.unpaired)
    }

    func testTheListIsCappedAndCountsTheRest() async {
        let fake = Fake()
        fake.snapshots["m1"] = SafeSnapshot(sessions: (0..<25).map { Self.session("s\($0)", status: "waiting") })
        let payload = await core(fake).payload()
        XCTAssertEqual(payload.items.count, WatchRelayCore.maxItems)
        XCTAssertEqual(payload.more, 5)
        XCTAssertEqual(payload.count, 25)
    }

    func testNoMacPaired() async {
        let fake = Fake()
        fake.machines = []
        let payload = await core(fake).payload()
        XCTAssertTrue(payload.unpaired)
        XCTAssertTrue(payload.items.isEmpty)
    }

    // MARK: Answers

    private func waitingFake() -> Fake {
        let fake = Fake()
        fake.snapshots["m1"] = SafeSnapshot(sessions: [Self.session("s1", status: "needs_approval",
                                                                    requests: [Self.approval("r1")])])
        return fake
    }

    func testAnAnswerGoesToTheExactRequestShown() async {
        let fake = waitingFake()
        let reply = await core(fake).handle(.answer(machine: "m1", session: "s1", request: "r1", option: "a1", allow: true))
        XCTAssertEqual(reply.outcome, .answered(allow: true))
        XCTAssertEqual(fake.answers, ["m1/s1/r1/a1"])
        XCTAssertNotNil(reply.payload)
    }

    func testDenySendsTheDenyOption() async {
        let fake = waitingFake()
        let reply = await core(fake).handle(.answer(machine: "m1", session: "s1", request: "r1", option: "d1", allow: false))
        XCTAssertEqual(reply.outcome, .answered(allow: false))
        XCTAssertEqual(fake.answers, ["m1/s1/r1/d1"])
    }

    func testAnAnsweredOrExpiredRequestIsNotSent() async {
        let fake = waitingFake()
        fake.snapshots["m1"] = SafeSnapshot(sessions: [Self.session("s1", status: "needs_approval",
                                                                    requests: [Self.approval("r2")])])
        let reply = await core(fake).handle(.answer(machine: "m1", session: "s1", request: "r1", option: "a1", allow: true))
        XCTAssertEqual(reply.outcome, .closed)
        XCTAssertTrue(fake.answers.isEmpty, "a newer request in the same session is not answered instead")
        XCTAssertEqual(reply.payload?.items.map(\.request), ["r2"])
    }

    func testAnAllowButtonNeverSendsADenyOptionOrTheOtherWayRound() async {
        let fake = waitingFake()
        let flipped = await core(fake).handle(.answer(machine: "m1", session: "s1", request: "r1", option: "d1", allow: true))
        let always = await core(fake).handle(.answer(machine: "m1", session: "s1", request: "r1", option: "aa", allow: true))
        let wrong = await core(fake).handle(.answer(machine: "m1", session: "s1", request: "r1", option: "a1", allow: false))
        for reply in [flipped, always, wrong] {
            guard case .failed = reply.outcome else { return XCTFail("sent \(reply.outcome)") }
        }
        XCTAssertTrue(fake.answers.isEmpty)
    }

    func testTooLongToReadIsNotAllowedFromTheWatch() async {
        let fake = Fake()
        fake.snapshots["m1"] = SafeSnapshot(sessions: [Self.session("s1", status: "needs_approval",
                                                                    requests: [Self.approval("r1", truncated: true)])])
        let reply = await core(fake).handle(.answer(machine: "m1", session: "s1", request: "r1", option: "a1", allow: true))
        guard case .failed(let message) = reply.outcome else { return XCTFail("\(reply.outcome)") }
        XCTAssertTrue(message.contains("too long"))
        XCTAssertTrue(fake.answers.isEmpty)
    }

    func testTheMacSayingItWasAlreadyAnsweredShowsAsClosed() async {
        let fake = waitingFake()
        fake.answerError = QuickAnswer.Failure.status(409, "that request was already answered or closed")
        let reply = await core(fake).handle(.answer(machine: "m1", session: "s1", request: "r1", option: "a1", allow: true))
        XCTAssertEqual(reply.outcome, .closed)
    }

    func testAnotherErrorIsShownAsNotSent() async {
        let fake = waitingFake()
        fake.answerError = QuickAnswer.Failure.status(500, "disk full")
        let reply = await core(fake).handle(.answer(machine: "m1", session: "s1", request: "r1", option: "a1", allow: true))
        XCTAssertEqual(reply.outcome, .failed("disk full"))
        XCTAssertEqual(reply.outcome.summary, "Not sent: disk full")
        XCTAssertFalse(reply.outcome.settled)
    }

    func testAMacThatCanNotBeReachedSendsNothing() async {
        let fake = waitingFake()
        fake.down = ["m1"]
        let reply = await core(fake).handle(.answer(machine: "m1", session: "s1", request: "r1", option: "a1", allow: true))
        guard case .failed(let message) = reply.outcome else { return XCTFail("\(reply.outcome)") }
        XCTAssertTrue(message.contains("Can't reach m1"))
        XCTAssertTrue(fake.answers.isEmpty)
    }

    /// Notifications from a phone paired with one Mac don't say which: it is looked up.
    func testANotificationWithoutAMacFindsTheOneWithTheRequest() async {
        let fake = waitingFake()
        fake.machines = [Self.mac("m0"), Self.mac("m1")]
        let reply = await core(fake).handle(.answer(machine: "", session: "s1", request: "r1", option: "a1", allow: true))
        XCTAssertEqual(reply.outcome, .answered(allow: true))
        XCTAssertEqual(fake.answers, ["m1/s1/r1/a1"])
    }

    func testAnUnpairedMacIsNotAsked() async {
        let fake = waitingFake()
        let reply = await core(fake).handle(.answer(machine: "gone", session: "s1", request: "r1", option: "a1", allow: true))
        guard case .failed = reply.outcome else { return XCTFail("\(reply.outcome)") }
        XCTAssertTrue(fake.answers.isEmpty)
    }

    // MARK: Messages and replies

    func testADictatedMessageGoesToThatSession() async {
        let fake = waitingFake()
        let reply = await core(fake).handle(.prompt(machine: "m1", session: "s1", text: "  run the tests \n"))
        XCTAssertEqual(reply.outcome, .sent)
        XCTAssertEqual(fake.prompts, ["m1/s1/run the tests"])
        let empty = await core(fake).handle(.prompt(machine: "m1", session: "s1", text: "  "))
        XCTAssertEqual(empty.outcome, .failed("Nothing to send."))
        XCTAssertEqual(fake.prompts.count, 1)
    }

    func testTheLastReplyIsShort() async {
        let fake = waitingFake()
        fake.reply = String(repeating: "word ", count: 400)
        let reply = await core(fake).handle(.lastReply(machine: "m1", session: "s1"))
        guard case .reply(let text?) = reply.outcome else { return XCTFail("\(reply.outcome)") }
        XCTAssertEqual(text.count, WatchRelayCore.replyChars)
        XCTAssertTrue(text.hasSuffix("…"))
    }

    // MARK: The wire and the voice

    func testMessagesSurviveTheTripToTheWatch() throws {
        let requests: [WatchRequest] = [
            .refresh,
            .answer(machine: "m", session: "s", request: "r", option: "o", allow: false),
            .prompt(machine: "m", session: "s", text: "hej"),
            .lastReply(machine: "m", session: "s"),
        ]
        for r in requests {
            XCTAssertEqual(WatchWire.decode(WatchRequest.self, WatchWire.encode(r)), r)
        }
        let payload = WatchPayload(items: WatchRelayCore.items(on: "m1", SafeSnapshot(sessions: [
            Self.session("s1", status: "needs_approval", requests: [Self.approval("r1")]),
        ])), more: 2, unreachable: ["x"], atMs: 5)
        for outcome: WatchReply.Outcome in [.listed, .answered(allow: true), .closed, .sent, .reply(nil), .reply("r"), .failed("f")] {
            let reply = WatchReply(outcome: outcome, payload: payload)
            XCTAssertEqual(WatchWire.decode(WatchReply.self, WatchWire.encode(reply)), reply)
        }
        XCTAssertNil(WatchWire.decode(WatchRequest.self, Data("{\"bogus\":{}}".utf8)))
        XCTAssertLessThan(WatchWire.encode(WatchReply(outcome: .listed, payload: payload)).count, 65_000)
    }

    func testSpokenAnswers() {
        XCTAssertEqual(WatchVoice.decision(from: "Allow"), true)
        XCTAssertEqual(WatchVoice.decision(from: "yes, allow it."), true)
        XCTAssertEqual(WatchVoice.decision(from: "Deny"), false)
        XCTAssertEqual(WatchVoice.decision(from: "no"), false)
        XCTAssertNil(WatchVoice.decision(from: "don't allow"))
        XCTAssertNil(WatchVoice.decision(from: "Don’t allow that"))
        XCTAssertNil(WatchVoice.decision(from: "do not allow"))
        XCTAssertNil(WatchVoice.decision(from: "yes no"))
        XCTAssertNil(WatchVoice.decision(from: "allowance"))
        XCTAssertNil(WatchVoice.decision(from: "hello"))
    }

    func testOutcomesSayWhatHappened() {
        XCTAssertEqual(WatchReply.Outcome.closed.summary, "Already answered or expired. Nothing was sent.")
        XCTAssertTrue(WatchReply.Outcome.closed.settled)
        XCTAssertEqual(WatchReply.Outcome.answered(allow: true).summary, "Allowed ✓")
    }
}
