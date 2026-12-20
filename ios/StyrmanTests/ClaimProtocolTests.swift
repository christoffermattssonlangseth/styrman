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
        #expect(c.coverage == nil)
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

        var covered = theirs
        covered.coverage = ClaimCoverage(claimerId: theirs.claimedBy, coverId: "p-me",
                                         coverName: "Alice", expiresMs: 2_000)
        #expect(InboxClaimFilter.mine.matches(claim: covered, myPersonId: "p-me"))
        #expect(InboxClaimFilter.mine.matches(claim: covered, myPersonId: theirs.claimedBy))
    }
}

extension ClaimProtocolTests {
    @Test func coverageSheetOffersPresetsAndValidatesCustomExpiry() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try #require(TimeZone(identifier: "Europe/Stockholm"))
        let now = try #require(calendar.date(from: DateComponents(year: 2026, month: 12, day: 20, hour: 21)))
        var model = CoverageSheetModel(claimerId: "anna")
        #expect(model.request(now: now) == nil)
        model.coverId = "anna"
        #expect(model.request(now: now) == nil)
        model.coverId = "bo"

        for (duration, seconds): (CoverageSheetModel.Duration, TimeInterval) in [
            (.halfHour, 1800), (.hour, 3600), (.twoHours, 7200), (.endOfDay, 10800)
        ] {
            model.duration = duration
            let request = try #require(model.request(now: now, calendar: calendar))
            #expect(request.coverId == "bo")
            #expect(request.claimerId == "anna")
            #expect(request.expiresMs == Int64(now.addingTimeInterval(seconds).timeIntervalSince1970 * 1000))
        }

        model.duration = .custom
        model.customExpiry = now.addingTimeInterval(300)
        #expect(model.request(now: now) == nil)
        model.customExpiry = now.addingTimeInterval(CoverageSheetModel.maximumDuration + 1)
        #expect(model.request(now: now) == nil)
        model.customExpiry = now.addingTimeInterval(900)
        #expect(model.request(now: now)?.expiresMs == Int64(model.customExpiry.timeIntervalSince1970 * 1000))
    }
}
