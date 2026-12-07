// Night runs over HTTP (see docs/night-runs.md): list, detail, lock, start, stop,
// apply a winning variant to a branch, and confirm an explore lead into a draft plan.

import Foundation

/// Talks to one Mac's night-runs API.
extension DaemonConnection {
    func nights() async throws -> [NightSummary] {
        let (data, status) = try await httpCall("v1/nights", timeout: 15)
        guard status == 200 else { throw Self.nightsFailure(status, data) }
        return try NightsJSON.decoder.decode(NightList.self, from: data).nights
    }

    func night(_ id: String) async throws -> NightDetail {
        let (data, status) = try await httpCall("v1/nights/\(id)", timeout: 15)
        guard status == 200 else { throw Self.nightsFailure(status, data) }
        return try NightsJSON.decoder.decode(NightDetail.self, from: data)
    }

    func lockNight(_ id: String) async throws -> NightDetail {
        let (data, status) = try await httpCall("v1/nights/\(id)/lock", method: "POST", timeout: 20)
        guard status == 200 else { throw Self.nightsFailure(status, data) }
        return try NightsJSON.decoder.decode(NightDetail.self, from: data)
    }

    func startNight(_ id: String) async throws -> NightDetail {
        let (data, status) = try await httpCall("v1/nights/\(id)/start", method: "POST", timeout: 20)
        guard status == 200 else { throw Self.nightsFailure(status, data) }
        return try NightsJSON.decoder.decode(NightDetail.self, from: data)
    }

    func stopNight(_ id: String) async throws -> NightDetail {
        let (data, status) = try await httpCall("v1/nights/\(id)/stop", method: "POST", timeout: 20)
        guard status == 200 else { throw Self.nightsFailure(status, data) }
        return try NightsJSON.decoder.decode(NightDetail.self, from: data)
    }

    func applyNight(_ id: String, variant: String) async throws -> NightApplyResponse {
        let body = try NightsJSON.encoder.encode(NightApplyRequest(variant: variant))
        let (data, status) = try await httpCall("v1/nights/\(id)/apply", method: "POST", body: body, timeout: 30)
        guard status == 200 else { throw Self.nightsFailure(status, data) }
        return try NightsJSON.decoder.decode(NightApplyResponse.self, from: data)
    }

    func confirmNightLead(_ id: String, lead: Int) async throws -> NightConfirmResponse {
        let body = try NightsJSON.encoder.encode(NightConfirmRequest(lead: lead))
        let (data, status) = try await httpCall("v1/nights/\(id)/confirm", method: "POST", body: body, timeout: 20)
        guard status == 200 else { throw Self.nightsFailure(status, data) }
        return try NightsJSON.decoder.decode(NightConfirmResponse.self, from: data)
    }

    private static func nightsFailure(_ status: Int, _ data: Data) -> Error {
        let message = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])?["error"] as? String
        switch status {
        case 404 where message == nil:
            return QuickAnswer.Failure.status(status, "This Mac doesn't support night runs yet. Update Styrman on the Mac.")
        case 403:
            return QuickAnswer.Failure.status(status, message ?? "You aren't allowed to do that.")
        default:
            return QuickAnswer.Failure.status(status, message ?? "Couldn't load night runs (\(status)).")
        }
    }
}
