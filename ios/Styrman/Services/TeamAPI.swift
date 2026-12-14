// Team mode HTTP client for pairing sign-in challenges, device reauthentication,
// people/workspace queries, and owner admin request submission.

import Foundation

enum TeamAPI {
    static func pairChallenge(httpBase: URL, code: String, session: URLSession = .shared) async throws -> SignInChallenge {
        var req = URLRequest(url: httpBase.appending(path: "v1/pair/challenge"))
        req.httpMethod = "POST"
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.timeoutInterval = 15
        req.httpBody = try JSONEncoder().encode(PairingChallengeRequest(code: code))
        let (data, resp) = try await send(req, session: session)
        let status = (resp as? HTTPURLResponse)?.statusCode ?? 0
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        return try JSONDecoder().decode(SignInChallenge.self, from: data)
    }

    static func reauthChallenge(_ c: Credentials, session: URLSession = .shared) async throws -> SignInChallenge {
        var req = URLRequest(url: c.httpBase.appending(path: "v1/reauth/challenge"))
        req.httpMethod = "POST"
        req.setValue("Bearer \(c.token)", forHTTPHeaderField: "Authorization")
        req.timeoutInterval = 15
        let (data, resp) = try await send(req, session: session)
        let status = (resp as? HTTPURLResponse)?.statusCode ?? 0
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        return try JSONDecoder().decode(SignInChallenge.self, from: data)
    }

    static func reauth(_ c: Credentials, proof: SignInProof, session: URLSession = .shared) async throws -> Credentials {
        var req = URLRequest(url: c.httpBase.appending(path: "v1/reauth"))
        req.httpMethod = "POST"
        req.setValue("Bearer \(c.token)", forHTTPHeaderField: "Authorization")
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.timeoutInterval = 15
        req.httpBody = try JSONEncoder().encode(proof)
        let (data, resp) = try await send(req, session: session)
        let status = (resp as? HTTPURLResponse)?.statusCode ?? 0
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        let r = try JSONDecoder().decode(PairResponse.self, from: data)
        return Credentials(
            wsURL: c.wsURL,
            token: r.token,
            deviceId: r.deviceId,
            host: r.host,
            lanURLs: c.lanURLs,
            lanCert: c.lanCert,
            tailscaleURLs: c.tailscaleURLs
        )
    }

    static func people(_ c: Credentials, session: URLSession = .shared) async throws -> [TeamPerson] {
        var req = URLRequest(url: c.httpBase.appending(path: "v1/people"))
        req.setValue("Bearer \(c.token)", forHTTPHeaderField: "Authorization")
        req.timeoutInterval = 12
        let (data, resp) = try await send(req, session: session)
        let status = (resp as? HTTPURLResponse)?.statusCode ?? 0
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        return try JSONDecoder().decode(TeamPeople.self, from: data).people
    }

    static func workspaces(_ c: Credentials, session: URLSession = .shared) async throws -> [TeamWorkspace] {
        var req = URLRequest(url: c.httpBase.appending(path: "v1/workspaces"))
        req.setValue("Bearer \(c.token)", forHTTPHeaderField: "Authorization")
        req.timeoutInterval = 12
        let (data, resp) = try await send(req, session: session)
        let status = (resp as? HTTPURLResponse)?.statusCode ?? 0
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        return try JSONDecoder().decode(TeamWorkspaces.self, from: data).workspaces
    }

    static func submitAdmin(_ c: Credentials, change: AdminChange, session: URLSession = .shared) async throws -> AdminRequest {
        var req = URLRequest(url: c.httpBase.appending(path: "v1/admin/requests"))
        req.httpMethod = "POST"
        req.setValue("Bearer \(c.token)", forHTTPHeaderField: "Authorization")
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.timeoutInterval = 15
        req.httpBody = try JSONEncoder().encode(change)
        let (data, resp) = try await send(req, session: session)
        let status = (resp as? HTTPURLResponse)?.statusCode ?? 0
        guard status == 202 || status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        return try JSONDecoder().decode(AdminRequest.self, from: data)
    }

    private static func send(_ req: URLRequest, session: URLSession) async throws -> (Data, URLResponse) {
        do {
            return try await session.data(for: req)
        } catch {
            throw PairingError.unreachable(error.localizedDescription)
        }
    }
}

extension SignInProvider {
    var identityProvider: IdentityProvider? {
        IdentityProvider(rawValue: provider.lowercased())
    }
}

extension DaemonConnection: Identifiable {}
