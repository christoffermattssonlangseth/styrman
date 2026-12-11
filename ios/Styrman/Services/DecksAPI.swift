// Card decks over HTTP (see docs/card-deck.md): list, detail, in-memory-only
// image downloads, answer posting, and cancel.

import Foundation

/// Talks to one Mac's card-decks API.
extension DaemonConnection {
    func fetchDecks() async throws -> [DeckSummary] {
        let (data, status) = try await httpCall("v1/decks", timeout: 15, ephemeral: true)
        guard status == 200 else { throw Self.deckFailure(status, data) }
        return try DeckJSON.decoder.decode(DeckList.self, from: data).decks
    }

    func fetchDeck(_ id: String) async throws -> DeckDetail {
        let (data, status) = try await httpCall("v1/decks/\(id)", timeout: 15, ephemeral: true)
        guard status == 200 else { throw Self.deckFailure(status, data) }
        return try DeckJSON.decoder.decode(DeckDetail.self, from: data)
    }

    /// Downloads one item's image (or context image) directly into memory using
    /// an ephemeral URLSession with no URLCache or disk storage.
    func fetchDeckImage(_ id: String, item n: Int, context: Bool = false) async throws -> Data {
        let q = context ? [URLQueryItem(name: "context", value: "1")] : []
        let (data, status) = try await httpCall(
            "v1/decks/\(id)/items/\(n)/image",
            query: q,
            timeout: 30,
            ephemeral: true
        )
        guard status == 200 else { throw Self.deckFailure(status, data) }
        return data
    }

    func postDeckAnswer(_ id: String, itemId: String, label: String) async throws -> DeckAnswerResponse {
        let body = try DeckJSON.encoder.encode(DeckAnswerRequest(id: itemId, label: label))
        let (data, status) = try await httpCall(
            "v1/decks/\(id)/answers",
            method: "POST",
            body: body,
            timeout: 15,
            ephemeral: true
        )
        guard status == 200 else { throw Self.deckFailure(status, data) }
        return try DeckJSON.decoder.decode(DeckAnswerResponse.self, from: data)
    }

    func cancelDeck(_ id: String) async throws -> DeckSummary {
        let (data, status) = try await httpCall(
            "v1/decks/\(id)/cancel",
            method: "POST",
            timeout: 15,
            ephemeral: true
        )
        guard status == 200 else { throw Self.deckFailure(status, data) }
        return try DeckJSON.decoder.decode(DeckSummary.self, from: data)
    }

    /// Silently refreshes `decks` on this connection when connected.
    func refreshDecks() async {
        #if DEBUG
        if isFixture { return }
        #endif
        guard state == .connected, credentials != nil || isDemo else { return }
        do {
            let list = try await fetchDecks()
            self.decks = list
        } catch {
            // Older daemons without /v1/decks return 404; stay quiet.
        }
        await refreshHumanTasks()
    }

    private static func deckFailure(_ status: Int, _ data: Data) -> Error {
        let message = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])?["error"] as? String
        switch status {
        case 404 where message == nil:
            return QuickAnswer.Failure.status(status, "This Mac doesn't support card decks yet. Update Styrman on the Mac.")
        case 403:
            return QuickAnswer.Failure.status(status, message ?? "You aren't allowed to do that.")
        default:
            return QuickAnswer.Failure.status(status, message ?? "Couldn't load card deck (\(status)).")
        }
    }
}
