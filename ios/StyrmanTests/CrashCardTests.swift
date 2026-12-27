import XCTest
@testable import Styrman

final class CrashCardTests: XCTestCase {
    private func ms(_ date: Date) -> Int64 { Int64(date.timeIntervalSince1970 * 1000) }

    func testCardsDecodeFromTheMacsNamesAndWithoutOptionalFields() throws {
        let json = """
        {"key":"a1b2","app":"iPhone","place":"SessionListView.apply","reason":"EXC_CRASH (SIGABRT)",
         "build":"99f365e1","crashed_ms":[5,3],"count":2,"arrived_ms":9,
         "frames":[{"binary":"Styrman","symbol":"SessionListView.apply(_:)","location":"SessionListView.swift:812",
                    "address":"Styrman + 0x10","own":true}],
         "rolled_back":"The watchdog put build 1834b026 back.","fix_session":"01S","later":1}
        """
        let list = try JSONDecoder().decode(CrashList.self, from: Data("{\"cards\":[\(json)]}".utf8))
        let card = try XCTUnwrap(list.cards?.first)
        XCTAssertEqual(card.crashedMs, [5, 3])
        XCTAssertEqual(card.frames.first?.location, "SessionListView.swift:812")
        XCTAssertEqual(card.rolledBack, "The watchdog put build 1834b026 back.")
        XCTAssertEqual(card.fixSession, "01S")

        let bare = try JSONDecoder().decode(CrashCard.self, from: Data(#"{"key":"k","frames":[{}]}"#.utf8))
        XCTAssertEqual(bare.count, 0)
        XCTAssertNil(bare.build)
        XCTAssertEqual(bare.frames.first?.own, false)
        XCTAssertTrue(try JSONDecoder().decode(CrashList.self, from: Data("{}".utf8)).cards == nil)
    }

    func testTheSummarySaysWhereWhichBuildAndHowOftenToday() {
        let calendar = Calendar(identifier: .gregorian)
        // Noon, so "a minute earlier" is the same day.
        let now = calendar.date(from: DateComponents(year: 2026, month: 12, day: 14, hour: 12))!
        let card = CrashCard(key: "k", app: "iPhone", place: "SessionListView.apply", build: "99f365e1",
                             crashedMs: [ms(now), ms(now.addingTimeInterval(-60))], count: 2)
        XCTAssertEqual(card.title, "iPhone app crashed")
        XCTAssertEqual(card.summary(now: now, calendar: calendar), "SessionListView.apply · build 99f365e1 · 2× today")

        let older = CrashCard(key: "k", app: "Mac", place: "Machines", crashedMs: [ms(now), ms(now.addingTimeInterval(-3 * 86_400))],
                              count: 5)
        XCTAssertEqual(older.summary(now: now, calendar: calendar), "Machines · build unknown · 1× today, 5× in all")
        let gone = CrashCard(key: "k", app: "Mac", place: "Machines", crashedMs: [ms(now.addingTimeInterval(-3 * 86_400))], count: 1)
        XCTAssertEqual(gone.times(now: now, calendar: calendar), "1×")
    }

    func testALateReportSaysSo() {
        let crashed = Date().addingTimeInterval(-86_400)
        var card = CrashCard(key: "k", app: "iPhone", place: "p", crashedMs: [ms(crashed)], count: 1,
                             arrivedMs: ms(crashed.addingTimeInterval(60)))
        XCTAssertFalse(card.arrivedLate)
        card.arrivedMs = ms(Date())
        XCTAssertTrue(card.arrivedLate, "MetricKit's report came the next day")
    }
}
