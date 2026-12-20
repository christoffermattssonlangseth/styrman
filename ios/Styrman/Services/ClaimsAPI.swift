// Team Inbox claims, notes, and hand-off HTTP client (see crates/styrd/src/api.rs).

import Foundation

extension DaemonConnection {
    /// Current user's `TeamPerson` on this Mac, if linked in team mode.
    var currentTeamPerson: TeamPerson? {
        guard let myDeviceId = credentials?.deviceId else { return nil }
        return teamPeople.first(where: { p in p.devices.contains { $0.id == myDeviceId } })
    }

    var canClaimItems: Bool {
        guard teamModeSupported else { return false }
        guard let role = currentTeamPerson?.role.lowercased() else { return false }
        return role != "viewer"
    }

    var canReassignClaims: Bool {
        guard teamModeSupported else { return false }
        guard let role = currentTeamPerson?.role.lowercased() else { return false }
        return role == "approver" || role == "owner"
    }

    func claim(for kind: ClaimKind, itemId: String) -> InboxClaim? {
        claims.first(where: { $0.itemKind == kind && $0.itemId == itemId })
    }

    func fetchClaims() async throws -> [InboxClaim] {
        let (data, status) = try await httpCall(
            "v1/claims", query: [URLQueryItem(name: "include_tasks", value: "true")], timeout: 12
        )
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        return try ClaimsJSON.decoder.decode(InboxClaims.self, from: data).claims
    }

    @discardableResult
    func claimItem(kind: ClaimKind, itemId: String) async throws -> InboxClaim {
        let body = try ClaimsJSON.encoder.encode(ClaimItemRequest(itemKind: kind, itemId: itemId))
        let (data, status) = try await httpCall("v1/claims", method: "POST", body: body, timeout: 12)
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        let updated = try ClaimsJSON.decoder.decode(InboxClaim.self, from: data)
        upsertLocalClaim(updated)
        return updated
    }

    func unclaimItem(kind: ClaimKind, itemId: String) async throws {
        let body = try ClaimsJSON.encoder.encode(UnclaimItemRequest(itemKind: kind, itemId: itemId))
        let (data, status) = try await httpCall("v1/claims/unclaim", method: "POST", body: body, timeout: 12)
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        claims.removeAll { $0.itemKind == kind && $0.itemId == itemId }
    }

    @discardableResult
    func addClaimNote(kind: ClaimKind, itemId: String, text: String) async throws -> InboxClaim {
        let body = try ClaimsJSON.encoder.encode(AddClaimNoteRequest(itemKind: kind, itemId: itemId, text: text))
        let (data, status) = try await httpCall("v1/claims/notes", method: "POST", body: body, timeout: 12)
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        let updated = try ClaimsJSON.decoder.decode(InboxClaim.self, from: data)
        upsertLocalClaim(updated)
        return updated
    }

    @discardableResult
    func handOffItem(kind: ClaimKind, itemId: String, toPersonId: String, note: String? = nil) async throws -> InboxClaim {
        let trimmedNote = note?.trimmingCharacters(in: .whitespacesAndNewlines)
        let req = HandOffRequest(
            itemKind: kind,
            itemId: itemId,
            toPersonId: toPersonId,
            note: (trimmedNote?.isEmpty == false) ? trimmedNote : nil
        )
        let body = try ClaimsJSON.encoder.encode(req)
        let (data, status) = try await httpCall("v1/claims/handoff", method: "POST", body: body, timeout: 12)
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        let updated = try ClaimsJSON.decoder.decode(InboxClaim.self, from: data)
        upsertLocalClaim(updated)
        return updated
    }

    func refreshClaimCoverageAndClaims() async {
        await refreshClaims()
        #if DEBUG
        if isFixture { return }
        #endif
        guard state == .connected, teamModeSupported, credentials != nil else { return }
        do {
            let (data, status) = try await httpCall("v1/claims/coverage", timeout: 12)
            if status == 200 {
                claimCoverage = try ClaimsJSON.decoder.decode([ClaimCoverage].self, from: data)
            } else if status == 404 {
                claimCoverage = nil
            }
        } catch {
            // Keep the last known coverage during a transient connection failure.
        }
    }

    func setClaimCoverage(_ request: SetClaimCoverage) async throws {
        let body = try ClaimsJSON.encoder.encode(request)
        let (data, status) = try await httpCall("v1/claims/coverage", method: "POST", body: body, timeout: 12)
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        let grant = try ClaimsJSON.decoder.decode(ClaimCoverage.self, from: data)
        claimCoverage = (claimCoverage ?? []).filter { $0.claimerId != grant.claimerId } + [grant]
        await refreshClaims()
    }

    func endClaimCoverage(claimerId: String) async throws {
        let (data, status) = try await httpCall("v1/claims/coverage/\(claimerId)", method: "DELETE", timeout: 12)
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        claimCoverage?.removeAll { $0.claimerId == claimerId }
        await refreshClaims()
    }

    func refreshClaims() async {
        #if DEBUG
        if isFixture { return }
        #endif
        guard state == .connected, teamModeSupported, credentials != nil else { return }
        do {
            claims = try await fetchClaims()
        } catch let err as TeamAPIError where err.status == 404 {
            claims = []
        } catch {
            // Stay quiet on transient network errors.
        }
    }

    private func upsertLocalClaim(_ claim: InboxClaim) {
        if let idx = claims.firstIndex(where: { $0.itemKind == claim.itemKind && $0.itemId == claim.itemId }) {
            claims[idx] = claim
        } else {
            claims.insert(claim, at: 0)
        }
    }
}
