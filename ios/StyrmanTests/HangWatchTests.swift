#if DEBUG
import XCTest
@testable import Styrman

/// The crash rehearsal's hang watch (`HangWatch` in Diagnostics.swift): a silence
/// counts as a hang only when the test isn't reading the accessibility tree.
final class HangWatchTests: XCTestCase {
    func testASilenceOverTheLimitIsAHangUnlessTheTestIsReading() {
        XCTAssertTrue(HangWatch.isHang(silent: 2.5, limit: 2, quiet: false))
        XCTAssertFalse(HangWatch.isHang(silent: 2.5, limit: 2, quiet: true))
        XCTAssertFalse(HangWatch.isHang(silent: 1.9, limit: 2, quiet: false))
    }

    func testTheFlagFileIsTheTestsAndOnlyWhenSet() throws {
        XCTAssertNil(HangWatch.quietFlagPath([:]))
        XCTAssertNil(HangWatch.quietFlagPath(["STYR_HANG_QUIET": ""]))
        XCTAssertFalse(HangWatch.quietFlagExists(at: nil))

        let path = NSTemporaryDirectory() + "hang-quiet-\(UUID().uuidString)"
        XCTAssertEqual(HangWatch.quietFlagPath(["STYR_HANG_QUIET": path]), path)
        XCTAssertFalse(HangWatch.quietFlagExists(at: path))
        FileManager.default.createFile(atPath: path, contents: nil)
        defer { try? FileManager.default.removeItem(atPath: path) }
        XCTAssertTrue(HangWatch.quietFlagExists(at: path))
    }
}
#endif
