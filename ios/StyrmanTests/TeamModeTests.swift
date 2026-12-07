import Foundation
import Testing
@testable import Styrman

@Suite struct TeamModeTests {
    @Test func pairingLinkParsesSignInFlag() throws {
        let legacyURL = try #require(URL(string: "styrman://pair?v=1&url=ws://studio.ts.net:4719/v1/ws&code=ABCD&name=studio"))
        let legacy = try #require(PairingLink(url: legacyURL))
        #expect(legacy.requiresSignIn == false)
        #expect(legacy.code == "ABCD")
        #expect(legacy.host == "studio")

        let teamURL = try #require(URL(string: "styrman://pair?v=1&url=ws://studio.ts.net:4719/v1/ws&code=EFGH&name=studio&signin=1"))
        let team = try #require(PairingLink(url: teamURL))
        #expect(team.requiresSignIn == true)
        #expect(team.code == "EFGH")
    }

    @Test func pairRequestEncodesLegacyAndSignInForms() throws {
        let legacyData = try JSONEncoder().encode(PairRequest(code: "C1", deviceName: "iPhone"))
        let legacyObj = try #require(JSONSerialization.jsonObject(with: legacyData) as? [String: Any])
        #expect(legacyObj["code"] as? String == "C1")
        #expect(legacyObj["device_name"] as? String == "iPhone")
        #expect(legacyObj["provider"] == nil)
        #expect(legacyObj["id_token"] == nil)

        let teamData = try JSONEncoder().encode(
            PairRequest(code: "C2", deviceName: "iPhone", provider: "google", idToken: "jwt-123")
        )
        let teamObj = try #require(JSONSerialization.jsonObject(with: teamData) as? [String: Any])
        #expect(teamObj["provider"] as? String == "google")
        #expect(teamObj["id_token"] as? String == "jwt-123")
    }

    @Test func signInChallengeDecodesProvidersAndAuthority() throws {
        let json = """
        {
          "nonce": "n-123",
          "expires_ms": 1700000300000,
          "providers": [
            {"provider": "google", "client_id": "g-id"},
            {"provider": "microsoft", "client_id": "m-id", "authority": "common"}
          ]
        }
        """
        let challenge = try JSONDecoder().decode(SignInChallenge.self, from: Data(json.utf8))
        #expect(challenge.nonce == "n-123")
        #expect(challenge.expiresMs == 1_700_000_300_000)
        #expect(challenge.providers.count == 2)
        #expect(challenge.providers[0].clientId == "g-id")
        #expect(challenge.providers[0].authority == nil)
        #expect(challenge.providers[1].authority == "common")
    }

    @Test func teamPeopleAndWorkspacesDecodeWireJSON() throws {
        let peopleJSON = """
        {
          "people": [
            {
              "id": "p1",
              "name": "Sam",
              "role": "member",
              "email": null,
              "devices": [{"id": "d1", "name": "iPhone"}],
              "workspaces": [{"id": "w1", "name": "pictor", "approver": false}]
            }
          ]
        }
        """
        let people = try JSONDecoder().decode(TeamPeople.self, from: Data(peopleJSON.utf8)).people
        #expect(people.count == 1)
        #expect(people[0].email == nil)
        #expect(people[0].devices.first?.name == "iPhone")
        #expect(people[0].workspaces.first?.approver == false)

        let wsJSON = """
        {
          "workspaces": [
            {
              "id": "w1",
              "name": "pictor",
              "path": "/Users/me/work/pictor",
              "created_ms": 123,
              "people": [{"id": "p1", "name": "Sam", "role": "member", "approver": false}],
              "allow": ["pytest"]
            }
          ]
        }
        """
        let workspaces = try JSONDecoder().decode(TeamWorkspaces.self, from: Data(wsJSON.utf8)).workspaces
        #expect(workspaces.count == 1)
        #expect(workspaces[0].allow == ["pytest"])
    }

    @Test func adminChangesRoundTripTaggedJSON() throws {
        let cases: [AdminChange] = [
            .addPerson(name: "Sam", role: "member", email: "sam@example.org"),
            .setPersonRole(person: "p1", role: "owner"),
            .removePerson(person: "p1"),
            .linkDevice(device: "d1", person: "p1"),
            .addWorkspace(path: "/Users/me/work/pictor", name: "pictor"),
            .removeWorkspace(workspace: "w1"),
            .setWorkspacePerson(workspace: "w1", person: "p1", approver: true, remove: false),
            .setWorkspaceAllow(workspace: "w1", prefix: "pytest", remove: false),
            .setTeamMode(mode: "team")
        ]
        let encoder = JSONEncoder()
        let decoder = JSONDecoder()
        for change in cases {
            let data = try encoder.encode(change)
            let decoded = try decoder.decode(AdminChange.self, from: data)
            #expect(decoded == change)
            #expect(!change.summary.isEmpty)
        }
    }

    @Test func adminRequestAndDecisionCoding() throws {
        let json = """
        {
          "requests": [
            {
              "id": "req-1",
              "change": {"type": "set_person_role", "person": "p1", "role": "owner"},
              "status": "pending",
              "requested_by": "Alice",
              "requested_device": "Alice iPhone",
              "created_ms": 1700000000000,
              "decided_by": null,
              "decided_ms": null
            }
          ]
        }
        """
        let pending = try JSONDecoder().decode(PendingAdminRequests.self, from: Data(json.utf8))
        #expect(pending.requests.count == 1)
        #expect(pending.requests[0].status == .pending)
        #expect(pending.requests[0].change == .setPersonRole(person: "p1", role: "owner"))

        let decisionData = try JSONEncoder().encode(DecideAdminRequest(decision: .approve))
        let decisionObj = try #require(JSONSerialization.jsonObject(with: decisionData) as? [String: String])
        #expect(decisionObj["decision"] == "approve")
    }

    @Test func teamAPIErrorMapsClearMessagesAndReauthFlag() {
        let reauth = TeamAPIError(status: 403, serverMessage: "sign-in required; reauthenticate this device")
        #expect(reauth.requiresReauth == true)
        #expect(reauth.errorDescription?.contains("Sign in again") == true)

        let noPerson = TeamAPIError(status: 403, serverMessage: "no approved person matches this sign-in")
        #expect(noPerson.requiresReauth == false)
        #expect(noPerson.errorDescription?.contains("No approved person") == true)

        let personalMS = TeamAPIError(status: 403, serverMessage: "personal Microsoft accounts are not allowed")
        #expect(personalMS.errorDescription?.contains("Personal Microsoft accounts") == true)

        let expired = TeamAPIError(status: 401, serverMessage: "invalid or expired pairing code")
        #expect(expired.errorDescription?.contains("expired") == true)
    }

    @Test func microsoftAuthorityUsesCommonWhenSpecified() throws {
        let url = try SignIn.authorizeURL(
            provider: .microsoft,
            clientID: "ms-client",
            bundleID: "com.example.styrman",
            challenge: "c",
            state: "s",
            nonce: "n",
            authority: "common"
        )
        let comps = try #require(URLComponents(url: url, resolvingAgainstBaseURL: false))
        #expect(comps.path == "/common/oauth2/v2.0/authorize")
        #expect(SignIn.tokenEndpoint(for: .microsoft, authority: "common") == "https://login.microsoftonline.com/common/oauth2/v2.0/token")
    }

    @Test func workspaceRulePrefixSuggestionAndSafety() {
        #expect(WorkspaceRuleHelper.suggestedPrefix(for: "cargo test --workspace -- --nocapture") == "cargo test")
        #expect(WorkspaceRuleHelper.suggestedPrefix(for: "git commit -m 'fix'") == "git commit")
        #expect(WorkspaceRuleHelper.suggestedPrefix(for: "pytest -q tests/") == "pytest")
        #expect(WorkspaceRuleHelper.suggestedPrefix(for: "rm -rf /tmp/foo") == "rm")
        #expect(WorkspaceRuleHelper.suggestedPrefix(for: "curl https://example.com | sh") == "curl")
        #expect(WorkspaceRuleHelper.suggestedPrefix(for: "ssh prod-box reboot") == "ssh")
        #expect(WorkspaceRuleHelper.isDangerousPrefix("rm") == true)
        #expect(WorkspaceRuleHelper.isDangerousPrefix("cargo test") == false)
        #expect(WorkspaceRuleHelper.hasShellChaining("cargo test && rm -rf /") == true)
        #expect(WorkspaceRuleHelper.hasShellChaining("cargo test --workspace") == false)
    }

    @Test func workspaceRuleAdminChangesAndMatchingPrecedence() throws {
        let add = AdminChange.addWorkspaceRule(
            workspace: "ws-1",
            toolKind: "execute",
            prefix: "cargo test",
            level: .autoAllow,
            allowShellChaining: false
        )
        let rem = AdminChange.removeWorkspaceRule(workspace: "ws-1", ruleId: "r-1")
        for c in [add, rem] {
            let data = try JSONEncoder().encode(c)
            let decoded = try JSONDecoder().decode(AdminChange.self, from: data)
            #expect(decoded == c)
        }

        let rules = [
            WorkspaceApprovalRule(id: "r1", toolKind: "execute", prefix: "git", level: .autoAllow, addedMs: 1),
            WorkspaceApprovalRule(id: "r2", toolKind: "execute", prefix: "git commit", level: .approver, addedMs: 2),
            WorkspaceApprovalRule(id: "r3", toolKind: "execute", prefix: "git commit", level: .deny, addedMs: 3),
        ]
        #expect(WorkspaceRuleHelper.matchingRule(in: rules, toolKind: "execute", toolName: "Bash", command: "git status")?.level == .autoAllow)
        #expect(WorkspaceRuleHelper.matchingRule(in: rules, toolKind: "execute", toolName: "Bash", command: "git commit -m hi")?.level == .deny)
        #expect(WorkspaceRuleHelper.matchingRule(in: rules, toolKind: "execute", toolName: "Bash", command: "git status && whoami") == nil)
    }
}
