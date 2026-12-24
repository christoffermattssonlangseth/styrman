import Network
import XCTest
@testable import Styrman

final class SiriTests: XCTestCase {
    private func decode(_ json: String) throws -> StatusLine {
        try JSONDecoder().decode(StatusLine.self, from: Data(json.utf8))
    }

    func testDecodesStatusLine() throws {
        let line = try decode("""
        {"text":"1 thing needs you. Nothing is moving or ready.","needs_you":1,"moving":0,"ready":0,
         "lead":"L1","oldest":{"session":"S1","request":"R1","spoken":"Codex wants to run a command.","since_ms":60000},
         "at_ms":2000}
        """)
        XCTAssertEqual(line.needsYou, 1)
        XCTAssertEqual(line.lead, "L1")
        XCTAssertEqual(line.oldest?.sinceMs, 60000)
        let bare = try decode(#"{"text":"Nothing."}"#)
        XCTAssertNil(bare.lead)
        XCTAssertNil(bare.oldest)
    }

    func testReadsTheOldestRequest() {
        let oldest = StatusLine.Oldest(session: "S1", request: "R1", spoken: "Codex wants to run a command.",
                                       sinceMs: 60_000)
        let line = StatusLine(text: "", needsYou: 3, oldest: oldest)
        XCTAssertEqual(SiriAnswer.needs(line, now: Date(timeIntervalSince1970: 60 + 5 * 60)),
                       "Codex wants to run a command. Waiting for 5 minutes. 2 more after that.")
        XCTAssertEqual(SiriAnswer.needs(StatusLine(text: "")), "Nothing needs you.")
        XCTAssertEqual(SiriAnswer.needs(StatusLine(text: "", needsYou: 1)),
                       "No question is waiting, but 1 thing needs you. Open Styrman to see.")
    }

    func testKeepsTheLastAnswer() throws {
        let defaults = try XCTUnwrap(UserDefaults(suiteName: "SiriTests"))
        defer { defaults.removePersistentDomain(forName: "SiriTests") }
        XCTAssertNil(SiriStatus.remembered(device: "d", in: defaults))
        let line = StatusLine(text: "Nothing needs you.", atMs: 1000)
        SiriStatus.remember(line, device: "d", in: defaults)
        XCTAssertEqual(SiriStatus.remembered(device: "d", in: defaults), line)
        XCTAssertTrue(SiriAnswer.lastKnown(line.text, at: .now).hasPrefix("I couldn't reach your Mac. Last known at "))
    }

    private func machine(_ name: String) -> Credentials {
        Credentials(wsURL: URL(string: "ws://\(name).example.ts.net:4719/v1/ws")!, token: "t", deviceId: name, host: name)
    }

    func testNeverTellsAnotherMacsLead() async {
        let paired = Paired(machines: [machine("home"), machine("work")], current: "home")
        let sent = Sent()
        let send: @Sendable (Credentials, String, String) async throws -> Void = { c, lead, _ in
            await sent.add("\(c.deviceId):\(lead)")
        }
        let asleep = await SiriStatus.tellLead("Ship it", paired: paired, fetch: { c in
            if c.deviceId == "home" { throw SiriStatus.Failure.unreachable }
            return SiriStatus.Reached(line: StatusLine(text: "", lead: "W"), machine: c)
        }, send: send)
        XCTAssertEqual(asleep, "I couldn't reach home, so nothing was sent.")
        let noLead = await SiriStatus.tellLead("Ship it", paired: paired, fetch: { c in
            SiriStatus.Reached(line: StatusLine(text: "", lead: c.deviceId == "home" ? nil : "W"), machine: c)
        }, send: send)
        XCTAssertEqual(noLead, "The Lead isn't running on home, so nothing was sent.")
        let none = await sent.all
        XCTAssertEqual(none, [])
        let ok = await SiriStatus.tellLead("Ship it", paired: paired, fetch: { c in
            SiriStatus.Reached(line: StatusLine(text: "", lead: "H"), machine: c)
        }, send: send)
        XCTAssertEqual(ok, "Sent to the Lead on home.")
        let all = await sent.all
        XCTAssertEqual(all, ["home:H"])
    }

    func testBareTailscaleAddressesSkipTheURLLoadingSystem() {
        XCTAssertTrue(SiriTransport.isDirect(URL(string: "http://100.126.1.2:4719/v1/status-line")!))
        XCTAssertFalse(SiriTransport.isDirect(URL(string: "http://mac.example.ts.net:4719/v1/status-line")!))
        XCTAssertFalse(SiriTransport.isDirect(URL(string: "http://192.168.1.2/")!))
    }

    func testDirectRequestReadsAReply() async throws {
        let listener = try NWListener(using: .tcp, on: .any)
        let ready = expectation(description: "listening")
        listener.stateUpdateHandler = { if case .ready = $0 { ready.fulfill() } }
        listener.newConnectionHandler = { connection in
            connection.start(queue: .global())
            connection.receive(minimumIncompleteLength: 1, maximumLength: 4096) { data, _, _, _ in
                let asked = String(data: data ?? Data(), encoding: .utf8) ?? ""
                let ok = asked.hasPrefix("GET /v1/status-line HTTP/1.1\r\n") && asked.contains("Authorization: Bearer t")
                let reply = "HTTP/1.1 \(ok ? 200 : 400) X\r\nContent-Length: 2\r\n\r\nhi"
                connection.send(content: Data(reply.utf8), completion: .contentProcessed { _ in })
            }
        }
        listener.start(queue: .global())
        defer { listener.cancel() }
        await fulfillment(of: [ready], timeout: 5)
        let port = try XCTUnwrap(listener.port).rawValue
        var request = URLRequest(url: URL(string: "http://127.0.0.1:\(port)/v1/status-line")!)
        request.setValue("Bearer t", forHTTPHeaderField: "Authorization")
        request.timeoutInterval = 5
        let (data, response) = try await SiriTransport.direct(request)
        XCTAssertEqual((response as? HTTPURLResponse)?.statusCode, 200)
        XCTAssertEqual(data, Data("hi".utf8))
        XCTAssertNil(SiriTransport.parse(Data("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhi".utf8), finished: false))
    }
}

private actor Sent {
    var all: [String] = []
    func add(_ s: String) { all.append(s) }
}
