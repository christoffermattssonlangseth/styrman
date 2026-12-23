import XCTest
@testable import Styrman

final class LaunchGuardTests: XCTestCase {
    private let file = URL.temporaryDirectory.appending(path: "LaunchGuardTests/launch-guard")

    override func setUp() { try? FileManager.default.removeItem(at: file) }

    override func tearDown() { try? FileManager.default.removeItem(at: file) }

    /// One process: true if it opens the safe screen.
    private func launch(_ then: (inout LaunchGuard) -> Void = { _ in }) -> Bool {
        var launches = LaunchGuard(file: file)
        let safe = launches.begin()
        then(&launches)
        return safe
    }

    func testTheCountIsOnDiskAsSoonAsALaunchStarts() throws {
        XCTAssertFalse(launch())
        XCTAssertEqual(try String(contentsOf: file, encoding: .utf8), "1")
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

/// A Mac: what it serves over HTTP by path, and over a socket by what is sent.
private final class FakeMac: @unchecked Sendable {
    private let lock = NSLock()
    var down: Set<String> = []
    var pages: [String: (Int, String)] = [:]
    var replies: [String: [String]] = [:]
    private(set) var log: [String] = []

    func note(_ line: String) { lock.withLock { log.append(line) } }

    var wire: SafeWire {
        SafeWire(
            http: { request, pin in
                let url = request.url!
                if self.down.contains(url.host()!) { throw URLError(.cannotConnectToHost) }
                self.note("\(request.httpMethod ?? "GET") \(url.host()!)\(url.path())\(pin == nil ? "" : " pinned")")
                let (status, body) = self.pages[url.path()] ?? (404, "{}")
                return (Data(body.utf8), status)
            },
            socket: { request, _ in Socket(mac: self, host: request.url!.host()!) })
    }

    final class Socket: SafeSocket, @unchecked Sendable {
        let mac: FakeMac
        let host: String
        private let lock = NSLock()
        private var queue: [String]

        init(mac: FakeMac, host: String) {
            self.mac = mac
            self.host = host
            queue = mac.down.contains(host) ? [] : mac.replies["connect"] ?? []
        }

        func send(_ text: String) async throws {
            let sent = try JSONSerialization.jsonObject(with: Data(text.utf8)) as? [String: Any]
            // A command is named by what it carries.
            let type = ((sent?["command"] as? [String: Any]) ?? sent)?["type"] as? String ?? ""
            mac.note("\(type) \(host)")
            lock.withLock { queue += mac.replies[type] ?? [] }
        }

        func receive() async throws -> String {
            try lock.withLock {
                if queue.isEmpty { throw URLError(.cannotConnectToHost) }
                return queue.removeFirst()
            }
        }

        func close() {}
    }
}

final class SafeClientTests: XCTestCase {
    private let cert = String(repeating: "ab", count: 32)

    private var mac: Credentials {
        Credentials(wsURL: URL(string: "ws://mac.tail.ts.net:7/v1/ws")!, token: "t", deviceId: "d", host: "Mac",
                    lanURLs: [URL(string: "wss://192.168.1.5:8/v1/ws")!], lanCert: cert,
                    tailscaleURLs: [URL(string: "ws://100.90.1.2:7/v1/ws")!])
    }

    private let hello = #"{"type":"hello","protocol":1,"daemon_version":"0","device_id":"d","host":"Mac","warnings":[],"history_windows_supported":true}"#
    private let sessions = #"{"type":"sessions","sessions":[{"id":"s1","agent":"claude","native_id":"n","cwd":"/x/repo","title":null,"model":null,"shared":true,"status":"needs_approval","accepts_prompts":true,"created_ms":1,"updated_ms":2,"last_seq":3}]}"#
    private let window = #"{"type":"history_window","session":"s1","window_from_seq":1,"last_seq":3,"complete":true,"events":[{"session":"s1","seq":2,"at_ms":1,"source":"hook","kind":{"type":"permission_requested","request":"r1","tool":{"name":"Bash","kind":"execute","title":"Run","input":{"command":"rm -rf build"}},"options":[{"id":"allow","kind":"allow_once","label":"Allow"},{"id":"key-esc","kind":"reject_once","label":"Esc"}]}}]}"#

    private func olderMac() -> FakeMac {
        let fake = FakeMac()
        fake.replies = ["connect": [hello, sessions], "subscribe": [window],
                        "send_prompt": [#"{"type":"prompt_queued","session":"s1","text":"go","position":1}"#]]
        return fake
    }

    func testRoutesAreTheNameTheTailscaleAddressThenTheLocalNetwork() {
        let routes = SafeRoute.all(mac)
        XCTAssertEqual(routes.map { $0.socket.host()! }, ["mac.tail.ts.net", "100.90.1.2", "192.168.1.5"])
        XCTAssertEqual(routes.map { $0.http?.scheme }, ["http", nil, "https"])
        XCTAssertEqual(routes[2].pin?.cert, cert)
    }

    func testAnOlderMacIsReadAndSentToOverWhatItHas() async throws {
        let fake = olderMac()
        let client = SafeClient(wire: fake.wire)
        let snapshot = try await client.snapshot(mac)
        XCTAssertEqual(snapshot.sessions.map(\.title), ["repo · Claude"])
        let request = try XCTUnwrap(snapshot.sessions.first?.requests.first)
        XCTAssertEqual(request.id, "r1")
        XCTAssertEqual(request.text, "rm -rf build")
        XCTAssertEqual(request.offered.map(\.id), ["allow"])
        fake.pages["/v1/prompt/s1"] = (200, "{}")
        try await client.prompt(mac, session: "s1", text: "go")
        XCTAssertEqual(fake.log.filter { $0.hasPrefix("POST") }, ["POST mac.tail.ts.net/v1/prompt/s1"])
    }

    func testWithTheNameGoneTheAddressIsUsedOverTheSocket() async throws {
        let fake = olderMac()
        fake.down = ["mac.tail.ts.net"]
        let client = SafeClient(wire: fake.wire)
        let snapshot = try await client.snapshot(mac)
        XCTAssertEqual(snapshot.sessions.first?.requests.map(\.id), ["r1"])
        try await client.prompt(mac, session: "s1", text: "go")
        XCTAssertEqual(fake.log.filter { $0.hasPrefix("send_prompt") }, ["send_prompt 100.90.1.2"])
        XCTAssertFalse(fake.log.contains { $0.hasPrefix("GET") || $0.hasPrefix("POST") })
    }

    func testTheLocalNetworkServesItPinned() async throws {
        let fake = FakeMac()
        fake.down = ["mac.tail.ts.net", "100.90.1.2"]
        fake.pages = ["/v1/safe": (200, #"{"sessions":[]}"#), "/v1/health": (200, "{}"),
                      "/v1/permission/s1/r1": (200, #"{"ok":true}"#)]
        let client = SafeClient(wire: fake.wire)
        _ = try await client.snapshot(mac)
        try await client.answer(mac, session: "s1", request: "r1", option: "allow")
        XCTAssertEqual(fake.log, ["GET 192.168.1.5/v1/safe pinned", "GET 192.168.1.5/v1/health pinned",
                                  "POST 192.168.1.5/v1/permission/s1/r1 pinned"])
    }

    func testARefusalIsNotRetriedElsewhere() async {
        let fake = FakeMac()
        fake.pages = ["/v1/health": (200, "{}"), "/v1/permission/s1/r1": (409, #"{"error":"closed"}"#)]
        do {
            try await SafeClient(wire: fake.wire).answer(mac, session: "s1", request: "r1", option: "allow")
            XCTFail("refused")
        } catch { XCTAssertEqual(error.localizedDescription, "closed") }
        XCTAssertEqual(fake.log.filter { $0.hasPrefix("POST") }.count, 1)
    }

    func testWhatIsReadOverTheSocketIsBoundedToo() {
        let tool = ToolInfo(name: "Bash", kind: .execute, title: "Run",
                            input: .object(["command": .string(String(repeating: "x", count: 100_000))]), locations: nil)
        let request = SafeBounds.request(id: "r", tool: tool, options: [
            .init(id: "allow", kind: .allowOnce, label: "Allow"), .init(id: "deny", kind: .rejectOnce, label: "Deny")])
        XCTAssertEqual(request.text.count, SafeBounds.text)
        XCTAssertEqual(request.detail?.count, SafeBounds.text)
        XCTAssertEqual(request.offered.map(\.id), ["deny"])
    }
}

final class SafeDraftTests: XCTestCase {
    @MainActor
    func testSendingKeepsWhatWasTypedMeanwhile() async {
        final class Gate: @unchecked Sendable { var release: CheckedContinuation<Void, Never>? }
        let gate = Gate()
        var backend = SafeBackend.sample()
        backend.prompt = { _, _, _ in await withCheckedContinuation { gate.release = $0 } }
        let model = SafeModel(backend: backend)
        let c = model.machines[0].credentials
        model.drafts["s1"] = "first"
        let sending = Task { await model.send(c, session: "s1") }
        while gate.release == nil { await Task.yield() }
        model.drafts["s1"] = "second"
        gate.release?.resume()
        await sending.value
        XCTAssertEqual(model.drafts["s1"], "second")
        XCTAssertEqual(model.results["s1"], "Sent ✓")
    }
}
