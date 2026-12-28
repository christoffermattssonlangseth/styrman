import Foundation
import Testing
@testable import Styrman

@MainActor
struct AppPairLinkTests {
    static let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    private func link(dir: String = "/Users/me/Lunta%20Agent", challenge: String = challenge,
                      callback: String = "lunta://styrman-paired", app: String = "lunta") -> String {
        "styrman://pair-app?app=\(app)&dir=\(dir)&challenge=\(challenge)&callback=\(callback)"
    }
    private func parse(_ s: String) -> Result<AppLink, AppLinkError>? { AppLink.parse(URL(string: s)!) }
    private func pair(_ s: String) -> PairAppLink? {
        if case .success(.pairApp(let p)) = parse(s) { return p }
        return nil
    }
    private func refused(_ s: String) -> Bool {
        if case .failure = parse(s) { return true }
        return false
    }

    @Test func goodLink() throws {
        let p = try #require(pair(link()))
        #expect(p.app == "lunta" && p.dir == "/Users/me/Lunta Agent" && p.challenge == Self.challenge)
        #expect(p.callback.absoluteString == "lunta://styrman-paired")
        #expect(AppPairing.question(for: p, mac: "Studio") == "Let Lunta run Claude and Codex in ~/Lunta Agent on Studio?")
    }

    @Test func homeDirs() {
        #expect(pair(link(dir: "~/Lunta%20Agent"))?.dir == "~/Lunta Agent")   // sent as given, never expanded here
        #expect(refused(link(dir: "~")))
        #expect(refused(link(dir: "~/")))
        #expect(refused(link(dir: "~bob/x")))
        #expect(refused(link(dir: "~/../x")))
        #expect(refused(link(dir: "/Users/me/../x")))
        #expect(pair(link(dir: "/opt/outside"))?.dir == "/opt/outside")   // outside home: the Mac decides
        #expect(refused(link(dir: "relative/x")))
    }

    @Test func dirProblems() {
        #expect(refused(link(dir: "/a/./b")))
        #expect(refused(link(dir: "/a/b%E2%80%AEc")))
        #expect(refused(link(dir: "/" + String(repeating: "a", count: 1001))))
        #expect(refused("styrman://pair-app?app=lunta&challenge=\(Self.challenge)&callback=lunta://styrman-paired"))
    }

    @Test func challengeMustBe43Base64url() {
        #expect(refused(link(challenge: String(Self.challenge.dropLast()))))
        #expect(refused(link(challenge: Self.challenge + "A")))
        #expect(refused(link(challenge: String(Self.challenge.dropLast()) + "=")))
        #expect(refused(link(challenge: String(Self.challenge.dropLast()) + "+")))
    }

    @Test func callbackAllowlist() {
        #expect(refused(link(callback: "evil://styrman-paired")))
        #expect(refused(link(callback: "https://example.com/x")))
        #expect(refused(link(callback: "lunta://open")))
        #expect(refused(link(callback: "lunta://styrman-paired?x=1")))
        #expect(refused(link(callback: "lunta://styrman-paired%23x")))
        #expect(refused(link(callback: "lunta://styrman-paired:1")))
        #expect(refused(link(app: "other")))
        #expect(refused(link(app: "Lunta")))
    }

    @Test func callbackURLCarriesCodeMacPinAndDir() throws {
        let p = try #require(pair(link()))
        let code = AppPairingCode(code: "abc123", macURL: "https://mac.tail.ts.net:8443", pin: "sha256/AA+/=", dir: "/Users/me/Lunta Agent")
        let url = try #require(AppPairing.callbackURL(for: p, code: code))
        let c = try #require(URLComponents(url: url, resolvingAgainstBaseURL: false))
        #expect(c.scheme == "lunta" && c.host == "styrman-paired")
        let q = Dictionary(uniqueKeysWithValues: (c.queryItems ?? []).map { ($0.name, $0.value ?? "") })
        #expect(q == ["code": "abc123", "mac": "https://mac.tail.ts.net:8443", "pin": "sha256/AA+/=", "dir": "/Users/me/Lunta Agent"])
        let old = AppPairingCode(code: "x", macURL: "m", pin: "p")
        #expect(!AppPairing.callbackURL(for: p, code: old)!.absoluteString.contains("dir="))
    }

    @Test func flowAllowOpensCallbackOnce() async throws {
        let p = try #require(pair(link(dir: "~/Lunta%20Agent")))
        var asked: [PairAppLink] = []
        var opened: [URL] = []
        let flow = AppPairFlow(link: p, approve: { asked.append($0); return AppPairingCode(code: "c", macURL: "m", pin: "p", dir: "/Users/me/Lunta Agent") },
                               open: { opened.append($0) })
        #expect(flow.canAllow)
        await flow.allow()
        await flow.allow()
        #expect(flow.state == .done && !flow.canAllow)
        #expect(asked == [p] && opened.count == 1)
        #expect(opened[0].absoluteString.hasPrefix("lunta://styrman-paired?code=c&mac=m&pin=p&dir="))
    }

    @Test func flowFailureOpensNothingAndCanRetry() async throws {
        let p = try #require(pair(link()))
        var opened = 0
        let flow = AppPairFlow(link: p, approve: { _ in throw AppPairingError("Not the owner") }, open: { _ in opened += 1 })
        await flow.allow()
        #expect(flow.state == .failed("Not the owner") && flow.canAllow && opened == 0)
    }

    @Test func flowRefuseOpensRefusalOnceAndSendsNoCode() async throws {
        let p = try #require(pair(link()))
        var asked = 0
        var opened: [URL] = []
        var denied: [PairAppLink] = []
        let flow = AppPairFlow(link: p, approve: { _ in asked += 1; throw AppPairingError("unused") },
                               open: { opened.append($0) }, deny: { denied.append($0) })
        flow.refuse()
        flow.refuse()
        #expect(flow.state == .refused && !flow.canAllow)
        #expect(opened.map(\.absoluteString) == ["lunta://styrman-paired?error=refused"])
        #expect(denied == [p] && asked == 0)
        await flow.allow()
        #expect(asked == 0, "a refused request can't be allowed afterwards")
    }

    @Test func flowRefuseAfterAllowDoesNothing() async throws {
        let p = try #require(pair(link()))
        var opened: [URL] = []
        let flow = AppPairFlow(link: p, approve: { _ in AppPairingCode(code: "c", macURL: "m", pin: "p") },
                               open: { opened.append($0) }, deny: { _ in Issue.record("denied after allow") })
        await flow.allow()
        flow.refuse()
        #expect(flow.state == .done && opened.count == 1)
    }

    @Test func protocolShapes() throws {
        let data = try JSONEncoder().encode(ClientMsg.approveAppPairing(app: "lunta", dir: "~/x", challenge: Self.challenge))
        let json = try #require(try JSONSerialization.jsonObject(with: data) as? [String: String])
        #expect(json == ["type": "approve_app_pairing", "app": "lunta", "dir": "~/x", "challenge": Self.challenge])
        let reply = #"{"type":"app_pairing_code","code":"c","mac_url":"https://m","pin":"p","dir":"/a","new":1}"#
        guard case .appPairingCode(let code) = try JSONDecoder().decode(ServerMsg.self, from: Data(reply.utf8)) else {
            Issue.record("not decoded"); return
        }
        #expect(code == AppPairingCode(code: "c", macURL: "https://m", pin: "p", dir: "/a"))
    }
}
