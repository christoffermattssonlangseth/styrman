// Crash cards from the Mac (owner only): see CrashesProtocol.swift.

import Foundation

extension DaemonConnection {
    func crashCards() async throws -> [CrashCard] {
        let (data, status) = try await httpCall("v1/crashes", timeout: 20)
        guard status == 200 else { throw Self.crashFailure(status, data) }
        return try JSONDecoder().decode(CrashList.self, from: data).cards ?? []
    }

    func fixCrash(_ key: String) async throws -> CrashFix {
        // A new worktree and agent can take a while.
        let (data, status) = try await httpCall("v1/crashes/\(key)/fix", method: "POST", body: Data("{}".utf8), timeout: 110)
        guard status == 200 else { throw Self.crashFailure(status, data) }
        return try JSONDecoder().decode(CrashFix.self, from: data)
    }

    /// `seen`: the newest crash time the card showed, so one that came in after
    /// it was loaded isn't dismissed with it.
    func crashDone(_ key: String, seen: Int64?) async throws {
        let query = seen.map { "?seen=\($0)" } ?? ""
        let (data, status) = try await httpCall("v1/crashes/\(key)/done\(query)", method: "POST", body: Data("{}".utf8), timeout: 20)
        guard status == 200 else { throw Self.crashFailure(status, data) }
    }

    private static func crashFailure(_ status: Int, _ data: Data) -> Error {
        let message = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])?["error"] as? String
        return QuickAnswer.Failure.status(status, message ?? "The Mac couldn't do that (\(status)).")
    }
}
