import Foundation
import Testing
@testable import Styrman

@Suite("ClaimProtocol")
struct ClaimProtocolTests {
    @Test func decodeInboxClaimsAndNotes() throws {
        let json = """
        {
          "claims": [
            {
              "item_kind": "session",
              "item_id": "sess-harbor-claude",
              "claimed_by": "p-anna",
              "claimed_by_name": "Anna Lind",
              "claimed_ms": 1765117000000,
              "handed_by": "p-bob",
              "handed_by_name": "Bob Patel",
              "notes": [
                {
                  "id": "note-1",
                  "author_id": "p-bob",
                  "author_name": "Bob Patel",
                  "text": "Looks like a flaky retry test, can you check?",
                  "created_ms": 1765117010000
                }
              ]
            }
          ]
        }
        """
        let decoded = try ClaimsJSON.decoder.decode(InboxClaims.self, from: Data(json.utf8))
        #expect(decoded.claims.count == 1)
        let c = decoded.claims[0]
        #expect(c.itemKind == .session)
        #expect(c.itemId == "sess-harbor-claude")
        #expect(c.claimedBy == "p-anna")
        #expect(c.claimedByName == "Anna Lind")
        #expect(c.handedByName == "Bob Patel")
        #expect(c.notes.count == 1)
        #expect(c.notes[0].authorName == "Bob Patel")
        #expect(InboxClaim.initials(for: c.claimedByName) == "AL")
        #expect(InboxClaim.initials(for: "Anna") == "AN")
    }

    @Test func filterModesMatchCorrectly() {
        let mine = InboxClaim(
            itemKind: .session,
            itemId: "s1",
            claimedBy: "p-me",
            claimedByName: "Alice",
            claimedMs: 1_000,
            handedBy: nil,
            handedByName: nil,
            notes: []
        )
        let theirs = InboxClaim(
            itemKind: .deck,
            itemId: "d1",
            claimedBy: "p-other",
            claimedByName: "Bob",
            claimedMs: 1_000,
            handedBy: nil,
            handedByName: nil,
            notes: []
        )

        #expect(InboxClaimFilter.all.matches(claim: mine, myPersonId: "p-me") == true)
        #expect(InboxClaimFilter.all.matches(claim: theirs, myPersonId: "p-me") == true)
        #expect(InboxClaimFilter.all.matches(claim: nil, myPersonId: "p-me") == true)

        #expect(InboxClaimFilter.mine.matches(claim: mine, myPersonId: "p-me") == true)
        #expect(InboxClaimFilter.mine.matches(claim: theirs, myPersonId: "p-me") == false)
        #expect(InboxClaimFilter.mine.matches(claim: nil, myPersonId: "p-me") == false)

        #expect(InboxClaimFilter.unclaimed.matches(claim: mine, myPersonId: "p-me") == false)
        #expect(InboxClaimFilter.unclaimed.matches(claim: theirs, myPersonId: "p-me") == false)
        #expect(InboxClaimFilter.unclaimed.matches(claim: nil, myPersonId: "p-me") == true)
    }
}
