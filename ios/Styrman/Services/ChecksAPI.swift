// "Done, checked" over HTTP (see crates/styrd/src/checks.rs): a run's output, and
// running a session's checks again.

import Foundation

extension DaemonConnection {
    /// A checks run with the last lines of its output.
    func checksRun(session: String, run: String) async throws -> ChecksRun {
        let (data, status) = try await httpCall("v1/checks/\(session)/\(run)", timeout: 15, ephemeral: true)
        guard status == 200 else {
            throw QuickAnswer.Failure.status(status, status == 404
                ? "The Mac no longer has this run's output."
                : "Couldn't load the output (\(status)).")
        }
        return try JSONDecoder().decode(ChecksRun.self, from: data)
    }

    /// Run the session's checks again now; the result shows in the conversation.
    func rerunChecks(session: String) async throws {
        let (data, status) = try await httpCall("v1/checks/\(session)/run", method: "POST", timeout: 15)
        guard status == 202 else {
            let message = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])?["error"] as? String
            throw QuickAnswer.Failure.status(status, message ?? "Couldn't run the checks (\(status)).")
        }
    }
}
