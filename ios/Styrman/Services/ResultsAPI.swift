// Results over HTTP (see crates/styrd/src/results_api.rs): list, one result with its
// versions, approve a version, and a version's bytes.

import Foundation

/// Talks to one Mac's results API.
extension DaemonConnection {
    func results(folder: String? = nil, session: String? = nil) async throws -> [ResultSummary] {
        var q: [URLQueryItem] = []
        if let folder { q.append(URLQueryItem(name: "folder", value: folder)) }
        if let session { q.append(URLQueryItem(name: "session", value: session)) }
        let (data, status) = try await httpCall("v1/results", query: q, timeout: 15)
        guard status == 200 else { throw Self.resultsFailure(status, data) }
        return try ResultsJSON.decoder.decode(ResultList.self, from: data).results
    }

    func result(_ id: String) async throws -> ResultDetail {
        let (data, status) = try await httpCall("v1/results/\(id)", timeout: 15)
        guard status == 200 else { throw Self.resultsFailure(status, data) }
        return try ResultsJSON.decoder.decode(ResultDetail.self, from: data)
    }

    func approveResult(_ id: String, version: Int) async throws -> ResultDetail {
        let body = try ResultsJSON.encoder.encode(ApproveResultRequest(version: version))
        let (data, status) = try await httpCall("v1/results/\(id)/approve", method: "POST", body: body, timeout: 15)
        guard status == 200 else { throw Self.resultsFailure(status, data) }
        return try ResultsJSON.decoder.decode(ResultDetail.self, from: data)
    }

    /// A version's bytes. A version never changes, so they're cached in memory.
    func resultFile(_ id: String, version: Int) async throws -> Data {
        let key = "\(credentials?.deviceId ?? "")/\(id)/\(version)" as NSString
        if !isDemo, let hit = ResultFileCache.shared.object(forKey: key) { return hit as Data }
        let (data, status) = try await httpCall("v1/results/\(id)/file",
                                                query: [URLQueryItem(name: "version", value: String(version))],
                                                timeout: 60)
        guard status == 200 else { throw Self.resultsFailure(status, data) }
        if !isDemo { ResultFileCache.shared.setObject(data as NSData, forKey: key, cost: data.count) }
        return data
    }

    private static func resultsFailure(_ status: Int, _ data: Data) -> Error {
        let message = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])?["error"] as? String
        switch status {
        case 404 where message == nil: return QuickAnswer.Failure.status(status, "This Mac doesn't keep results yet. Update Styrman on the Mac.")
        case 403: return QuickAnswer.Failure.status(status, message ?? "You aren't allowed to do that.")
        default: return QuickAnswer.Failure.status(status, message ?? "Couldn't load results (\(status)).")
        }
    }
}

private enum ResultFileCache {
    nonisolated(unsafe) static let shared: NSCache<NSString, NSData> = {  // NSCache is thread-safe
        let c = NSCache<NSString, NSData>()
        c.totalCostLimit = 64 * 1024 * 1024
        return c
    }()
}
