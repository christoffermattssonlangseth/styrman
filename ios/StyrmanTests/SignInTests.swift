import Foundation
import Testing
@testable import Styrman

@Suite struct SignInTests {
    @Test func pkceChallengeMatchesRFC7636Vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        #expect(SignIn.pkceChallenge(for: verifier) == expected)
    }

    @Test func googleAndMicrosoftRedirectAndAuthorizeURLs() throws {
        let gClient = "123456-abcdef.apps.googleusercontent.com"
        let bundleID = "com.example.styrman"

        #expect(SignIn.googleCallbackScheme(clientID: gClient) == "com.googleusercontent.apps.123456-abcdef")
        #expect(
            SignIn.redirectURI(provider: .google, clientID: gClient, bundleID: bundleID)
                == "com.googleusercontent.apps.123456-abcdef:/oauth2redirect"
        )
        #expect(
            SignIn.redirectURI(provider: .microsoft, clientID: "ms-client-id", bundleID: bundleID)
                == "msauth.com.example.styrman://auth"
        )

        let gURL = try SignIn.authorizeURL(
            provider: .google,
            clientID: gClient,
            bundleID: bundleID,
            challenge: "chal-1",
            state: "st-1",
            nonce: "nc-1",
            loginHint: "alice@acme.com"
        )
        let gComps = try #require(URLComponents(url: gURL, resolvingAgainstBaseURL: false))
        #expect(gComps.host == "accounts.google.com")
        #expect(gComps.path == "/o/oauth2/v2/auth")
        let gQuery = Dictionary((gComps.queryItems ?? []).map { ($0.name, $0.value ?? "") }, uniquingKeysWith: { a, _ in a })
        #expect(gQuery["client_id"] == gClient)
        #expect(gQuery["response_type"] == "code")
        #expect(gQuery["redirect_uri"] == "com.googleusercontent.apps.123456-abcdef:/oauth2redirect")
        #expect(gQuery["scope"] == "openid email profile")
        #expect(gQuery["code_challenge"] == "chal-1")
        #expect(gQuery["code_challenge_method"] == "S256")
        #expect(gQuery["state"] == "st-1")
        #expect(gQuery["nonce"] == "nc-1")
        #expect(gQuery["prompt"] == "select_account")
        #expect(gQuery["login_hint"] == "alice@acme.com")

        let mURL = try SignIn.authorizeURL(
            provider: .microsoft,
            clientID: "ms-client-id",
            bundleID: bundleID,
            challenge: "chal-2",
            state: "st-2",
            nonce: "nc-2"
        )
        let mComps = try #require(URLComponents(url: mURL, resolvingAgainstBaseURL: false))
        #expect(mComps.host == "login.microsoftonline.com")
        #expect(mComps.path == "/organizations/oauth2/v2.0/authorize")
        let mQuery = Dictionary((mComps.queryItems ?? []).map { ($0.name, $0.value ?? "") }, uniquingKeysWith: { a, _ in a })
        #expect(mQuery["client_id"] == "ms-client-id")
        #expect(mQuery["redirect_uri"] == "msauth.com.example.styrman://auth")
        #expect(mQuery["login_hint"] == nil)
    }

    @Test func parseRedirectValidatesStateAndErrors() throws {
        let ok = try #require(URL(string: "msauth.com.example.styrman://auth?code=abc123&state=expected"))
        #expect(try SignIn.parseRedirect(ok, expectedState: "expected") == "abc123")

        let badState = try #require(URL(string: "msauth.com.example.styrman://auth?code=abc123&state=wrong"))
        #expect(throws: SignInError.stateMismatch) {
            try SignIn.parseRedirect(badState, expectedState: "expected")
        }

        let noCode = try #require(URL(string: "msauth.com.example.styrman://auth?state=expected"))
        #expect(throws: SignInError.missingCode) {
            try SignIn.parseRedirect(noCode, expectedState: "expected")
        }

        let errURL = try #require(URL(string: "com.googleusercontent.apps.123:/oauth2redirect?error=access_denied&error_description=User%20cancelled"))
        #expect(throws: SignInError.providerError(code: "access_denied", description: "User cancelled")) {
            try SignIn.parseRedirect(errURL, expectedState: "expected")
        }
    }

    @Test func emptyClientIDsReportUnavailable() {
        // Default build settings have empty client IDs unless overridden in Signing.local.xcconfig.
        #expect(!SignIn.isAvailable(.google) || SignIn.clientID(for: .google) != nil)
        #expect(!SignIn.isAvailable(.microsoft) || SignIn.clientID(for: .microsoft) != nil)
    }
}
