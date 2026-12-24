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
}
