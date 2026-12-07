// OIDC sign-in (Google and Microsoft Entra ID) on iOS and Mac Catalyst using
// ASWebAuthenticationSession + Authorization Code with PKCE (S256, no client secret).

import AuthenticationServices
import CryptoKit
import Foundation
import Security
#if os(macOS)
import AppKit
#elseif canImport(UIKit)
import UIKit
#endif

enum IdentityProvider: String, CaseIterable, Sendable, Hashable {
    case google
    case microsoft

    var displayName: String {
        switch self {
        case .google: "Google"
        case .microsoft: "Microsoft"
        }
    }
}

enum SignInError: LocalizedError, Equatable {
    case notConfigured(IdentityProvider)
    case cancelled
    case missingPresentationWindow
    case invalidURL
    case providerError(code: String, description: String?)
    case stateMismatch
    case missingCode
    case tokenExchangeFailed(String)
    case missingIDToken

    var errorDescription: String? {
        switch self {
        case .notConfigured(let p): "\(p.displayName) sign-in is not configured in this build."
        case .cancelled: "Sign-in was cancelled."
        case .missingPresentationWindow: "Couldn't find an active window for sign-in."
        case .invalidURL: "Couldn't build the sign-in URL."
        case .providerError(let code, let desc):
            if let desc, !desc.isEmpty { "\(desc) (\(code))" } else { "Sign-in failed (\(code))." }
        case .stateMismatch: "Sign-in response state did not match."
        case .missingCode: "Sign-in response did not include an authorization code."
        case .tokenExchangeFailed(let detail): "Couldn't complete sign-in: \(detail)"
        case .missingIDToken: "Provider response did not include an ID token."
        }
    }
}

enum SignIn {
    static let googleAuthEndpoint = "https://accounts.google.com/o/oauth2/v2/auth"
    static let googleTokenEndpoint = "https://oauth2.googleapis.com/token"
    static let microsoftAuthEndpoint = "https://login.microsoftonline.com/organizations/oauth2/v2.0/authorize"
    static let microsoftTokenEndpoint = "https://login.microsoftonline.com/organizations/oauth2/v2.0/token"
    static let scope = "openid email profile"

    static let googleClientIDKey = "StyrmanGoogleClientID"
    static let microsoftClientIDKey = "StyrmanMicrosoftClientID"

    /// Client ID from `Info.plist`, or nil when unset/empty.
    static func clientID(for provider: IdentityProvider, bundle: Bundle = .main) -> String? {
        let key = switch provider {
        case .google: googleClientIDKey
        case .microsoft: microsoftClientIDKey
        }
        guard let raw = bundle.object(forInfoDictionaryKey: key) as? String else { return nil }
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    static func bundleID(bundle: Bundle = .main) -> String {
        (bundle.object(forInfoDictionaryKey: "StyrmanAppBundleID") as? String)
            ?? bundle.bundleIdentifier
            ?? ""
    }

    static func isAvailable(_ provider: IdentityProvider, bundle: Bundle = .main) -> Bool {
        clientID(for: provider, bundle: bundle) != nil
    }

    /// Reversed iOS client ID scheme for Google, e.g.
    /// `"123-abc.apps.googleusercontent.com"` → `"com.googleusercontent.apps.123-abc"`.
    static func googleCallbackScheme(clientID: String) -> String {
        let trimmed = clientID.trimmingCharacters(in: .whitespacesAndNewlines)
        let suffix = ".apps.googleusercontent.com"
        let prefix = trimmed.hasSuffix(suffix) ? String(trimmed.dropLast(suffix.count)) : trimmed
        return "com.googleusercontent.apps.\(prefix)"
    }

    static func callbackScheme(provider: IdentityProvider, clientID: String, bundleID: String) -> String {
        switch provider {
        case .google: googleCallbackScheme(clientID: clientID)
        case .microsoft: "msauth.\(bundleID)"
        }
    }

    static func redirectURI(provider: IdentityProvider, clientID: String, bundleID: String) -> String {
        switch provider {
        case .google: "\(googleCallbackScheme(clientID: clientID)):/oauth2redirect"
        case .microsoft: "msauth.\(bundleID)://auth"
        }
    }

    static func tokenEndpoint(for provider: IdentityProvider, authority: String? = nil) -> String {
        switch provider {
        case .google:
            return googleTokenEndpoint
        case .microsoft:
            let tenant = (authority?.trimmingCharacters(in: .whitespacesAndNewlines)).flatMap { $0.isEmpty ? nil : $0 } ?? "organizations"
            return "https://login.microsoftonline.com/\(tenant)/oauth2/v2.0/token"
        }
    }

    static func authEndpoint(for provider: IdentityProvider, authority: String? = nil) -> String {
        switch provider {
        case .google:
            return googleAuthEndpoint
        case .microsoft:
            let tenant = (authority?.trimmingCharacters(in: .whitespacesAndNewlines)).flatMap { $0.isEmpty ? nil : $0 } ?? "organizations"
            return "https://login.microsoftonline.com/\(tenant)/oauth2/v2.0/authorize"
        }
    }

    /// RFC 7636 S256 PKCE code challenge: `BASE64URL-NOPAD(SHA256(ASCII(verifier)))`.
    static func pkceChallenge(for verifier: String) -> String {
        let digest = SHA256.hash(data: Data(verifier.utf8))
        return base64URLEncode(Data(digest))
    }

    static func base64URLEncode(_ data: Data) -> String {
        data.base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
    }

    static func randomURLSafeString(byteCount: Int = 32) -> String {
        var bytes = [UInt8](repeating: 0, count: byteCount)
        _ = SecRandomCopyBytes(kSecRandomDefault, byteCount, &bytes)
        return base64URLEncode(Data(bytes))
    }

    static func authorizeURL(
        provider: IdentityProvider,
        clientID: String,
        bundleID: String,
        challenge: String,
        state: String,
        nonce: String,
        loginHint: String? = nil,
        authority: String? = nil
    ) throws -> URL {
        let endpoint = authEndpoint(for: provider, authority: authority)
        guard var comps = URLComponents(string: endpoint) else {
            throw SignInError.invalidURL
        }
        var items: [URLQueryItem] = [
            URLQueryItem(name: "client_id", value: clientID),
            URLQueryItem(name: "response_type", value: "code"),
            URLQueryItem(name: "redirect_uri", value: redirectURI(provider: provider, clientID: clientID, bundleID: bundleID)),
            URLQueryItem(name: "scope", value: scope),
            URLQueryItem(name: "code_challenge", value: challenge),
            URLQueryItem(name: "code_challenge_method", value: "S256"),
            URLQueryItem(name: "state", value: state),
            URLQueryItem(name: "nonce", value: nonce),
            URLQueryItem(name: "prompt", value: "select_account"),
        ]
        if let hint = loginHint?.trimmingCharacters(in: .whitespacesAndNewlines), !hint.isEmpty {
            items.append(URLQueryItem(name: "login_hint", value: hint))
        }
        comps.queryItems = items
        guard let url = comps.url else { throw SignInError.invalidURL }
        return url
    }

    /// Parse the redirect URL returned by `ASWebAuthenticationSession`, validating `state`
    /// and returning the authorization `code`.
    static func parseRedirect(_ url: URL, expectedState: String) throws -> String {
        guard let comps = URLComponents(url: url, resolvingAgainstBaseURL: false) else {
            throw SignInError.invalidURL
        }
        let params = Dictionary(
            (comps.queryItems ?? []).map { ($0.name, $0.value ?? "") },
            uniquingKeysWith: { first, _ in first }
        )
        if let err = params["error"], !err.isEmpty {
            throw SignInError.providerError(code: err, description: params["error_description"])
        }
        guard let returnedState = params["state"], returnedState == expectedState else {
            throw SignInError.stateMismatch
        }
        guard let code = params["code"], !code.isEmpty else {
            throw SignInError.missingCode
        }
        return code
    }

    static func formEncoded(_ pairs: [(String, String)]) -> Data {
        var allowed = CharacterSet.alphanumerics
        allowed.insert(charactersIn: "-._~")
        let body = pairs.map { k, v in
            let ek = k.addingPercentEncoding(withAllowedCharacters: allowed) ?? k
            let ev = v.addingPercentEncoding(withAllowedCharacters: allowed) ?? v
            return "\(ek)=\(ev)"
        }.joined(separator: "&")
        return Data(body.utf8)
    }

    static func tokenRequestBody(
        provider: IdentityProvider,
        clientID: String,
        bundleID: String,
        code: String,
        verifier: String
    ) -> Data {
        formEncoded([
            ("grant_type", "authorization_code"),
            ("client_id", clientID),
            ("code", code),
            ("redirect_uri", redirectURI(provider: provider, clientID: clientID, bundleID: bundleID)),
            ("code_verifier", verifier),
        ])
    }

    /// Run interactive OIDC Authorization Code + PKCE sign-in and return the provider's `id_token`.
    static func idToken(
        provider: IdentityProvider,
        nonce: String,
        clientID explicitClientID: String? = nil,
        authority: String? = nil,
        loginHint: String? = nil,
        bundle: Bundle = .main,
        session urlSession: URLSession = .shared
    ) async throws -> String {
        let trimmedExplicit = explicitClientID?.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let clientID = (trimmedExplicit?.isEmpty == false ? trimmedExplicit : nil) ?? clientID(for: provider, bundle: bundle) else {
            throw SignInError.notConfigured(provider)
        }
        let bid = bundleID(bundle: bundle)
        let verifier = randomURLSafeString(byteCount: 32)
        let challenge = pkceChallenge(for: verifier)
        let state = randomURLSafeString(byteCount: 24)
        let authURL = try authorizeURL(
            provider: provider,
            clientID: clientID,
            bundleID: bid,
            challenge: challenge,
            state: state,
            nonce: nonce,
            loginHint: loginHint,
            authority: authority
        )
        let scheme = callbackScheme(provider: provider, clientID: clientID, bundleID: bid)
        let callbackURL = try await runWebAuth(url: authURL, callbackScheme: scheme)
        let code = try parseRedirect(callbackURL, expectedState: state)
        return try await exchangeCode(
            provider: provider,
            clientID: clientID,
            bundleID: bid,
            authority: authority,
            code: code,
            verifier: verifier,
            session: urlSession
        )
    }

    @MainActor
    private static func runWebAuth(url: URL, callbackScheme: String) async throws -> URL {
        let presenter = PresentationAnchor()
        guard presenter.resolveWindow() != nil else {
            throw SignInError.missingPresentationWindow
        }
        return try await withCheckedThrowingContinuation { cont in
            let session = ASWebAuthenticationSession(
                url: url,
                callbackURLScheme: callbackScheme
            ) { callbackURL, error in
                if let error {
                    let ns = error as NSError
                    if ns.domain == ASWebAuthenticationSessionErrorDomain,
                       ns.code == ASWebAuthenticationSessionError.canceledLogin.rawValue {
                        cont.resume(throwing: SignInError.cancelled)
                    } else {
                        cont.resume(throwing: error)
                    }
                    return
                }
                guard let callbackURL else {
                    cont.resume(throwing: SignInError.invalidURL)
                    return
                }
                cont.resume(returning: callbackURL)
            }
            session.presentationContextProvider = presenter
            if !session.start() {
                cont.resume(throwing: SignInError.invalidURL)
            }
        }
    }

    private struct TokenResponse: Decodable {
        let id_token: String?
        let error: String?
        let error_description: String?
    }

    private static func exchangeCode(
        provider: IdentityProvider,
        clientID: String,
        bundleID: String,
        authority: String? = nil,
        code: String,
        verifier: String,
        session: URLSession
    ) async throws -> String {
        guard let url = URL(string: tokenEndpoint(for: provider, authority: authority)) else {
            throw SignInError.invalidURL
        }
        var req = URLRequest(url: url)
        req.httpMethod = "POST"
        req.setValue("application/x-www-form-urlencoded", forHTTPHeaderField: "Content-Type")
        req.setValue("application/json", forHTTPHeaderField: "Accept")
        req.httpBody = tokenRequestBody(
            provider: provider,
            clientID: clientID,
            bundleID: bundleID,
            code: code,
            verifier: verifier
        )
        let (data, response) = try await session.data(for: req)
        let parsed = try? JSONDecoder().decode(TokenResponse.self, from: data)
        if let http = response as? HTTPURLResponse, !(200...299).contains(http.statusCode) {
            let detail = parsed?.error_description ?? parsed?.error ?? "HTTP \(http.statusCode)"
            throw SignInError.tokenExchangeFailed(detail)
        }
        if let err = parsed?.error, !err.isEmpty {
            throw SignInError.tokenExchangeFailed(parsed?.error_description ?? err)
        }
        guard let idToken = parsed?.id_token, !idToken.isEmpty else {
            throw SignInError.missingIDToken
        }
        return idToken
    }
}

@MainActor
private final class PresentationAnchor: NSObject, ASWebAuthenticationPresentationContextProviding {
    func resolveWindow() -> ASPresentationAnchor? {
        #if os(macOS)
        return NSApplication.shared.keyWindow ?? NSApplication.shared.windows.first
        #else
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        let active = scenes.first { $0.activationState == .foregroundActive } ?? scenes.first
        return active?.windows.first(where: \.isKeyWindow) ?? active?.windows.first
        #endif
    }

    func presentationAnchor(for session: ASWebAuthenticationSession) -> ASPresentationAnchor {
        resolveWindow() ?? ASPresentationAnchor()
    }
}
