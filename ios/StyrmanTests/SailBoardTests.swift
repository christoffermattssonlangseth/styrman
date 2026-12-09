import Foundation
import Testing
@testable import Styrman

/// The sailing game's workspace board on the wire.
struct SailBoardTests {
    private func decode(_ json: String) throws -> ServerMsg {
        try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8))
    }

    private func encode(_ msg: ClientMsg) throws -> [String: Any] {
        let data = try JSONEncoder().encode(msg)
        return try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
    }

    @Test func aBoardDecodesSkippingBrokenEntries() throws {
        guard case .sailBoard(let board) = try decode(#"""
            {"type":"sail_board","session":"S","workspace":"Harbour","place":2,"entries":[
              {"rank":1,"person":"p1","name":"Vik","miles":4.5,"coins":0,"at_ms":20},
              {"rank":2,"person":"p2","name":"Mia","miles":3.0,"coins":2,"at_ms":10,"me":true},
              {"rank":"broken"}]}
            """#)
        else { Issue.record("not a board"); return }
        #expect(board.session == "S" && board.exists)
        #expect(board.entries.map(\.name) == ["Vik", "Mia"])
        #expect(board.entries[1].me && !board.entries[0].me && board.entries[1].coins == 2)
        #expect(board.place == 2)
        #expect(board.placeLine == "2nd in Harbour")
        #expect(board.top(1).map(\.rank) == [1])
    }

    @Test func noWorkspaceMeansNoBoard() throws {
        guard case .sailBoard(let board) = try decode(#"{"type":"sail_board","session":"S"}"#)
        else { Issue.record("not a board"); return }
        #expect(!board.exists && board.entries.isEmpty && board.placeLine == nil)
    }

    @Test func runsEncodeAsStyrdReadsThem() throws {
        let post = try encode(.postSailRun(session: "S", miles: 2.5, coins: 3))
        #expect(post["type"] as? String == "post_sail_run" && post["session"] as? String == "S")
        #expect(post["miles"] as? Double == 2.5 && post["coins"] as? Int == 3)
        let get = try encode(.getSailBoard(session: "S"))
        #expect(get["type"] as? String == "get_sail_board" && get["session"] as? String == "S")
    }

    @Test func ordinals() {
        #expect([1, 2, 3, 4, 11, 12, 13, 21, 22, 101, 111].map(SailBoard.ordinal)
                == ["1st", "2nd", "3rd", "4th", "11th", "12th", "13th", "21st", "22nd", "101st", "111th"])
    }
}
