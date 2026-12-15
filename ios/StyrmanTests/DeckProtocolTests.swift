import Foundation
import Testing
@testable import Styrman

@Suite("DeckProtocol")
struct DeckProtocolTests {
    @Test(arguments: ["on", "off", "unknown"])
    func decodeShareResponse(funnel: String) throws {
        let json = """
        {"url":"https://mac.example.net/s/token","expires_ms":1765117000000,"funnel":"\(funnel)"}
        """
        let response = try DeckJSON.decoder.decode(DeckShareResponse.self, from: Data(json.utf8))
        #expect(response.url.absoluteString == "https://mac.example.net/s/token")
        #expect(response.expiresMs == 1_765_117_000_000)
        #expect(response.funnel.rawValue == funnel)
    }

    @Test func decodeEnableFunnelResponse() throws {
        let json = #"{"funnel":"on"}"#
        let response = try DeckJSON.decoder.decode(DeckFunnelResponse.self, from: Data(json.utf8))
        #expect(response.funnel == .on)
    }

    @Test func decodeUnshareResponse() throws {
        let json = #"{"revoked":true}"#
        let response = try DeckJSON.decoder.decode(DeckUnshareResponse.self, from: Data(json.utf8))
        #expect(response.revoked)
    }

    @Test func decodeFunnelApprovalConflict() throws {
        let json = #"{"error":"Funnel requires approval","url":"https://login.tailscale.com/admin"}"#
        let response = try DeckJSON.decoder.decode(DeckFunnelApproval.self, from: Data(json.utf8))
        #expect(response.localizedDescription == "Funnel requires approval")
        #expect(response.url?.absoluteString == "https://login.tailscale.com/admin")

        let withoutURL = #"{"error":"Funnel requires approval"}"#
        let responseWithoutURL = try DeckJSON.decoder.decode(DeckFunnelApproval.self, from: Data(withoutURL.utf8))
        #expect(responseWithoutURL.url == nil)
    }

    @Test func decodeDeckListAndSummaryFromSpec() throws {
        let json = """
        {
          "decks": [
            {
              "id": "01M9ABC",
              "title": "Batch 12",
              "source": "Pictor",
              "folder": "/Users/me/HagaViewer/phone_review/b12",
              "state": "open",
              "answered": 12,
              "total": 40,
              "created_ms": 1765117000000,
              "labels": {"right": "real", "left": "false", "up": "skip"}
            }
          ]
        }
        """
        let list = try DeckJSON.decoder.decode(DeckList.self, from: Data(json.utf8))
        #expect(list.decks.count == 1)
        let d = list.decks[0]
        #expect(d.id == "01M9ABC")
        #expect(d.title == "Batch 12")
        #expect(d.source == "Pictor")
        #expect(d.folder == "/Users/me/HagaViewer/phone_review/b12")
        #expect(d.state == .open)
        #expect(d.answered == 12)
        #expect(d.total == 40)
        #expect(d.remaining == 28)
        #expect(d.createdMs == 1_765_117_000_000)
        #expect(d.labels == DeckLabels(right: "real", left: "false", up: "skip"))
        #expect(d.summaryLine == "Pictor · Batch 12 · 28 to go")
    }

    @Test func decodeDeckDetailAndResumeIndex() throws {
        let json = """
        {
          "id": "01M9ABC",
          "title": "Batch 12",
          "source": "Pictor",
          "folder": "/Users/me/HagaViewer/phone_review/b12",
          "state": "open",
          "answered": 2,
          "total": 4,
          "created_ms": 1765117000000,
          "labels": {"right": "real", "left": "false"},
          "items": [
            {"n": 0, "id": "s-0001", "caption": "At488 · Biochain D", "has_context": true, "label": "real"},
            {"n": 1, "id": "s-0002", "caption": "At488 · Biochain D", "has_context": false, "label": "false"},
            {"n": 2, "id": "s-0003", "caption": "Cy3 · Biochain D", "has_context": true, "label": null},
            {"n": 3, "id": "s-0004", "caption": null, "has_context": false, "label": "unset"}
          ]
        }
        """
        let detail = try DeckJSON.decoder.decode(DeckDetail.self, from: Data(json.utf8))
        #expect(detail.labels.up == nil)
        #expect(detail.items.count == 4)
        #expect(detail.items[0].isAnswered == true)
        #expect(detail.items[1].isAnswered == true)
        #expect(detail.items[2].isAnswered == false)
        #expect(detail.items[3].isAnswered == false)
        #expect(detail.items[2].hasContext == true)
        #expect(detail.items[2].displayCaption == "Cy3 · Biochain D")
        #expect(detail.items[3].displayCaption == nil)
        #expect(detail.firstUnansweredIndex == 2)
    }

    @Test func decodeAnswerRequestAndResponse() throws {
        let req = DeckAnswerRequest(id: "s-0001", label: "real")
        let encoded = try DeckJSON.encoder.encode(req)
        let roundTrip = try DeckJSON.decoder.decode(DeckAnswerRequest.self, from: encoded)
        #expect(roundTrip == req)

        let respJson = """
        {"answered": 13, "total": 40, "state": "open"}
        """
        let resp = try DeckJSON.decoder.decode(DeckAnswerResponse.self, from: Data(respJson.utf8))
        #expect(resp.answered == 13)
        #expect(resp.total == 40)
        #expect(resp.state == .open)
    }
}

#if canImport(UIKit)
import UIKit

struct DeckLinkItemTests {
    @Test func copyGivesTheLinkAndMessagesGetTextWithTheLink() {
        let url = URL(string: "https://styrman-share.example.ts.net:8443/s/abc")!
        let copied = DeckLinkItem.item(for: .copyToPasteboard, url: url, title: "Set 4")
        #expect(copied as? URL == url)
        let sent = DeckLinkItem.item(for: .message, url: url, title: "Set 4")
        #expect(sent as? String == "Label this deck: Set 4\n\(url.absoluteString)")
    }
}
#endif
