import Foundation
import Testing
@testable import Styrman

@MainActor
struct ShipTests {
    private func decode(_ json: String) throws -> ServerMsg {
        try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8))
    }

    private func repos(_ json: String) throws -> [ShipRepo] {
        guard case .ship(let repos) = try decode(json) else {
            Issue.record("Expected ship")
            return []
        }
        return repos
    }

    private let checks = #"{"run":"r","state":"passed","summary":"12 tests pass","started_ms":1}"#
    private var ready: String {
        """
        {"type":"ship","repos":[{"repo":"/r/harbor","repo_name":"harbor","base":"main","base_commit":"b","sha256":"s",
          "recipe":[{"kind":"merge","commands":["Into main"]},{"kind":"polish","commands":[]}],
          "items":[{"id":"w1","title":"Menu","commit":"c1","note":"No removals","checks":\(checks),"changes":"1 file changed"},
                   {"id":"w2","title":"Font","commit":"c2","checks":\(checks)}],
          "left_out":[{"title":"Icon","reason":"No commit recorded"}]}]}
        """
    }

    @Test func decodesACardAndWhatItLacks() throws {
        let card = try #require(try repos(ready).first)
        #expect(card.headline == "Ship 2 changes in harbor: checks pass")
        #expect(card.canShip)
        #expect(card.recipe.map(\.kind) == [.merge, .unknown], "a step from a newer Mac")
        #expect(card.items[0].detail == "12 tests pass · 1 file changed · No removals")
        #expect(card.leftOut.first?.reason == "No commit recorded")

        let bare = try #require(try repos(#"{"type":"ship","repos":[{"repo":"/r","repo_name":"r"}]}"#).first)
        #expect(!bare.canShip && bare.items.isEmpty && bare.run == nil)
        #expect(try repos(#"{"type":"ship"}"#).isEmpty)
    }

    @Test func aRunSaysHowItGoes() throws {
        func card(_ outcome: String) throws -> ShipRepo {
            let json = """
                {"type":"ship","repos":[{"repo":"/r","repo_name":"r","run":{"id":"x","outcome":"\(outcome)","started_ms":1,
                  "titles":["Menu"],"steps":[{"kind":"health","state":"failed","summary":"exit 1","output":"no answer"}],
                  "message":"The health check failed."}}]}
                """
            return try #require(try repos(json).first)
        }
        #expect(try card("running").headline == "Shipping r")
        #expect(try card("running").isUnderWay)
        #expect(try card("queued").headline == "Waiting to ship r")
        #expect(try card("installed").headline == "Shipped r")
        #expect(try card("undone").headline == "Undone: r")
        #expect(try card("undo_failed").headline == "Undo failed: r")
        #expect(try card("paused_by_moon").run?.outcome == .unknown)
        #expect(try card("undone").run?.steps.first?.output == "no answer")
    }

    @Test func commandsMatchTheMac() throws {
        func fields(_ msg: ClientMsg) throws -> NSDictionary {
            try #require(JSONSerialization.jsonObject(with: JSONEncoder().encode(msg)) as? NSDictionary)
        }
        #expect(try fields(.shipSubscribe) == ["type": "ship_subscribe"])
        #expect(try fields(.shipUnsubscribe) == ["type": "ship_unsubscribe"])
        #expect(try fields(.acceptShip(repo: "/r", sha256: "s")) == ["type": "accept_ship", "repo": "/r", "sha256": "s"])
        #expect(try fields(.clearShip(repo: "/r", run: "x")) == ["type": "clear_ship", "repo": "/r", "run": "x"])
        #expect(try fields(.startShip(repo: "/r", sha256: "s", baseCommit: "b", items: [ShipPick(id: "w", commit: "c")]))
            == ["type": "start_ship", "repo": "/r", "sha256": "s", "base_commit": "b", "items": [["id": "w", "commit": "c"]]])
    }

    @Test func subscribesWhileOpenAndShipsWhatTheCardShowed() throws {
        let peer = ShipTestPeer()
        let connection = DaemonConnection(local: peer)
        let hello = #"{"type":"hello","protocol":1,"daemon_version":"0.1.0","device_id":"test","host":"Mac""#
        func types() -> [String] { peer.sent.compactMap { $0["type"] as? String }.filter { $0.contains("ship") } }

        // An older Mac, or a phone that isn't an owner's: nothing is asked.
        connection.receiveLocal(try decode(hello + "}"), frame: Data((hello + "}").utf8))
        connection.openShip()
        #expect(types().isEmpty)

        let supported = hello + #","ship_supported":true}"#
        connection.receiveLocal(try decode(supported), frame: Data(supported.utf8))
        #expect(types() == ["ship_subscribe"])
        connection.receiveLocal(try decode(ready))
        let card = try #require(connection.ship.repos.first)

        connection.startShip(card)
        #expect(connection.ship.pending)
        connection.startShip(card)
        #expect(types() == ["ship_subscribe", "start_ship"], "one tap, one ship")
        let items = try #require(peer.sent.last?["items"] as? [[String: String]])
        #expect(items == [["id": "w1", "commit": "c1"], ["id": "w2", "commit": "c2"]])

        connection.receiveLocal(try decode(#"{"type":"error","id":"ship","message":"This changed since the card was shown."}"#))
        #expect(connection.ship.error == "This changed since the card was shown.")
        #expect(!connection.ship.pending)

        // Only a ship whose undo failed has something to clear.
        connection.clearShip(card)
        #expect(types().last == "start_ship")
        let kept = #"{"type":"ship","repos":[{"repo":"/r","repo_name":"r","blocked":"The last undo failed.","run":{"id":"x","outcome":"undo_failed","kept":"/r/tree"}}]}"#
        connection.receiveLocal(try decode(kept))
        let failed = try #require(connection.ship.repos.first)
        #expect(failed.run?.kept == "/r/tree" && !failed.canShip)
        connection.clearShip(failed)
        #expect(peer.sent.last?["type"] as? String == "clear_ship" && peer.sent.last?["run"] as? String == "x")
        #expect(connection.ship.pending)

        connection.closeShip()
        #expect(types().last == "ship_unsubscribe")
        #expect(connection.ship.repos.isEmpty && connection.ship.error == nil)
    }
}

@MainActor
private final class ShipTestPeer: LocalDaemon {
    let host = "Mac"
    var sent: [[String: Any]] = []

    func start(on connection: DaemonConnection) {}

    func request(_ path: String, query: [URLQueryItem], method: String, body: Data?,
                 on connection: DaemonConnection) throws -> (Data, Int) {
        (Data(), 404)
    }

    func send(_ message: ClientMsg, on connection: DaemonConnection) -> Bool {
        guard let data = try? JSONEncoder().encode(message),
              let fields = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else { return false }
        sent.append(fields)
        return true
    }
}
