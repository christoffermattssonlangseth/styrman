// Links from other apps: `styrman://form/<slug>?checkout=…&<field>=…` and
// `styrman://new?agent=…&dir=…&prompt=…` open a prefilled screen (the owner still has to
// press Run / Start), and `lunta://open?id=…` links in replies open Lunta.
// Parsing only: no I/O, so it is unit-tested (AppLinkTests).

import Foundation
#if canImport(UIKit)
import UIKit
#elseif canImport(AppKit)
import AppKit
#endif

struct AppLinkError: Error, Equatable {
    let message: String
}

enum AppLink: Equatable {
    /// A saved form's run screen: `checkout` is the repo folder the form lives in,
    /// `values` the other parameters (field name → value; unknown names are dropped later).
    case form(slug: String, checkout: String, values: [String: String])
    /// The New Session sheet. Every part is optional except that a given `agent` must be known.
    case newSession(agent: AgentKind?, dir: String?, prompt: String?)
    /// `styrman://pair-app?…`: another app asks to be allowed to run agents in one folder.
    /// Nothing happens until the owner presses Allow.
    case pairApp(PairAppLink)

    static let promptLimit = 4000
    static let fieldLimit = 1000

    /// nil: not a link this handles (other hosts and paths stay ignored as before).
    static func parse(_ url: URL) -> Result<AppLink, AppLinkError>? {
        guard url.scheme?.lowercased() == "styrman",
              let c = URLComponents(url: url, resolvingAgainstBaseURL: false),
              let host = c.host?.lowercased() else { return nil }
        // First occurrence of a name wins; a later duplicate can't override it.
        var params: [String: String] = [:]
        var order: [String] = []
        for item in c.queryItems ?? [] where params[item.name] == nil {
            params[item.name] = item.value ?? ""
            order.append(item.name)
        }
        switch host {
        case "form": return parseForm(path: c.path, params: params, order: order)
        case "new": return parseNew(path: c.path, params: params)
        case "pair-app": return parsePairApp(path: c.path, params: params)
        default: return nil
        }
    }

    /// A parameter or form field name: plain ASCII, so it is safe to show in a message.
    static func isPlainName(_ name: String) -> Bool {
        (1...64).contains(name.utf8.count)
            && name.utf8.allSatisfy { ($0 >= 48 && $0 <= 57) || ($0 >= 65 && $0 <= 90) || ($0 >= 97 && $0 <= 122) || $0 == 95 || $0 == 45 || $0 == 46 }
    }

    /// Length is counted in unicode scalars (a letter with thousands of combining marks is
    /// one grapheme but thousands of scalars).
    static func length(_ text: String) -> Int { text.unicodeScalars.count }

    /// Direction overrides, zero-width and other invisible/format characters, and controls
    /// (a tab or newline is fine): they can disguise text in the screen that shows it.
    static func hasHiddenCharacters(_ text: String) -> Bool {
        text.unicodeScalars.contains { scalar in
            switch scalar.properties.generalCategory {
            case .format, .lineSeparator, .paragraphSeparator, .privateUse, .surrogate, .unassigned: return true
            case .control: return !["\n", "\t", "\r"].contains(scalar)
            default: return false
            }
        }
    }

    private static let hiddenMessage = "contains hidden or direction-control characters, so this link was not opened."

    private static func parseForm(path: String, params: [String: String], order: [String]) -> Result<AppLink, AppLinkError>? {
        let parts = path.split(separator: "/", omittingEmptySubsequences: true)
        // Any other path is not a form link: ignored, as unknown paths always were.
        guard parts.count == 1 else { return nil }
        let slug = String(parts[0])
        guard slug.count <= 200, slug.allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber || "-_.".contains($0)) }) else {
            return nil
        }
        guard let checkout = params["checkout"], !checkout.isEmpty else {
            return .failure(.init(message: "This link doesn't say which folder the form is in (checkout)."))
        }
        if let problem = pathProblem(checkout, name: "checkout") { return .failure(problem) }
        var values: [String: String] = [:]
        for name in order where name != "checkout" {
            // Names a form could never have are ignored (and never echoed).
            guard isPlainName(name) else { continue }
            let value = params[name] ?? ""
            if length(value) > fieldLimit {
                return .failure(.init(message: "“\(name)” is longer than \(fieldLimit) characters, so this link was not opened."))
            }
            if hasHiddenCharacters(value) {
                return .failure(.init(message: "“\(name)” \(hiddenMessage)"))
            }
            values[name] = value
        }
        return .success(.form(slug: slug, checkout: checkout, values: values))
    }

    private static func parseNew(path: String, params: [String: String]) -> Result<AppLink, AppLinkError>? {
        guard path.isEmpty || path == "/" else { return nil }
        var agent: AgentKind?
        if let raw = params["agent"], !raw.isEmpty {
            switch raw.lowercased() {
            case "claude": agent = .claude
            case "codex": agent = .codex
            default: return .failure(.init(message: "Unknown agent: use claude or codex."))
            }
        }
        var dir: String?
        if let raw = params["dir"], !raw.isEmpty {
            if let problem = pathProblem(raw, name: "dir") { return .failure(problem) }
            dir = raw
        }
        var prompt: String?
        if let raw = params["prompt"], !raw.isEmpty {
            if length(raw) > promptLimit {
                return .failure(.init(message: "The prompt is longer than \(promptLimit) characters, so this link was not opened."))
            }
            if hasHiddenCharacters(raw) {
                return .failure(.init(message: "The prompt \(hiddenMessage)"))
            }
            prompt = raw
        }
        return .success(.newSession(agent: agent, dir: dir, prompt: prompt))
    }

    private static func parsePairApp(path: String, params: [String: String]) -> Result<AppLink, AppLinkError>? {
        guard path.isEmpty || path == "/" else { return nil }
        let refused = "This link was not opened."
        guard let app = params["app"], isPlainName(app), app == app.lowercased(),
              let rule = AppPairing.rules[app] else {
            return .failure(.init(message: "Styrman doesn't know this app, so the link was not opened."))
        }
        guard let dir = params["dir"], !dir.isEmpty else {
            return .failure(.init(message: "This link doesn't say which folder (dir). \(refused)"))
        }
        if let problem = pathProblem(dir, name: "dir", allowHome: true) { return .failure(problem) }
        guard let challenge = params["challenge"], AppPairing.isChallenge(challenge) else {
            return .failure(.init(message: "This link's challenge is not valid. \(refused)"))
        }
        guard let raw = params["callback"], length(raw) <= 200, !hasHiddenCharacters(raw),
              let callback = URL(string: raw), rule.allows(callback) else {
            return .failure(.init(message: "This link's callback is not one \(rule.name) may use. \(refused)"))
        }
        return .success(.pairApp(PairAppLink(app: app, dir: dir, challenge: challenge, callback: callback)))
    }

    /// `allowHome`: a path starting with exactly `~/` is also fine (the Mac expands it, never
    /// this app); a bare `~` or `~user` is not.
    private static func pathProblem(_ path: String, name: String, allowHome: Bool = false) -> AppLinkError? {
        if length(path) > fieldLimit {
            return .init(message: "“\(name)” is longer than \(fieldLimit) characters, so this link was not opened.")
        }
        if hasHiddenCharacters(path) {
            return .init(message: "“\(name)” \(hiddenMessage)")
        }
        // Absolute and plain: no `.` or `..` segments, which could alias another folder.
        let home = allowHome && path.hasPrefix("~/")
        let segments = (home ? String(path.dropFirst(2)) : path).split(separator: "/", omittingEmptySubsequences: true)
        if (!path.hasPrefix("/") && !home) || (home && segments.isEmpty) || segments.contains(".") || segments.contains("..") {
            return .init(message: "“\(name)” must be an absolute folder path without . or .. parts.")
        }
        return nil
    }
}

/// A validated `styrman://pair-app` link.
struct PairAppLink: Equatable {
    let app: String
    let dir: String
    /// base64url(S256(verifier)), 43 characters.
    let challenge: String
    /// Where the code goes after Allow; already checked against the app's allowlist.
    let callback: URL

    var appName: String { AppPairing.rules[app]?.name ?? app }
}

/// What a code from the Mac becomes: the callback URL with `code`, `mac` and `pin`.
struct AppPairingCode: Equatable, Sendable {
    let code: String
    let macURL: String
    let pin: String
    /// The folder as the Mac resolved it (absolute); nil from a daemon that doesn't say.
    var dir: String? = nil
}

enum AppPairing {
    struct Rule {
        let name: String
        /// The only callback shape this app may use: its scheme and host, no query or fragment.
        let scheme: String
        let host: String

        func allows(_ url: URL) -> Bool {
            guard url.scheme?.lowercased() == scheme,
                  let c = URLComponents(url: url, resolvingAgainstBaseURL: false),
                  c.host?.lowercased() == host, c.path.isEmpty || c.path == "/",
                  c.user == nil, c.password == nil, c.port == nil,
                  c.query == nil, c.fragment == nil else { return false }
            return true
        }
    }

    /// App name → what it may do. Lunta only, for now.
    static let rules: [String: Rule] = [
        "lunta": Rule(name: "Lunta", scheme: "lunta", host: "styrman-paired"),
    ]

    /// base64url of a SHA-256: 43 characters of A–Z a–z 0–9 - _ (no padding).
    static func isChallenge(_ text: String) -> Bool {
        text.utf8.count == 43 && text.utf8.allSatisfy {
            ($0 >= 48 && $0 <= 57) || ($0 >= 65 && $0 <= 90) || ($0 >= 97 && $0 <= 122) || $0 == 45 || $0 == 95
        }
    }

    /// `<callback>?code=…&mac=…&pin=…`, or nil if the callback isn't allowed for the app.
    static func callbackURL(for link: PairAppLink, code: AppPairingCode) -> URL? {
        guard let rule = rules[link.app], rule.allows(link.callback),
              var c = URLComponents(url: link.callback, resolvingAgainstBaseURL: false) else { return nil }
        var allowed = CharacterSet.alphanumerics
        allowed.insert(charactersIn: "-._~")
        func enc(_ s: String) -> String { s.addingPercentEncoding(withAllowedCharacters: allowed) ?? "" }
        c.percentEncodedQuery = "code=\(enc(code.code))&mac=\(enc(code.macURL))&pin=\(enc(code.pin))" + (code.dir.map { "&dir=\(enc($0))" } ?? "")
        return c.url
    }

    /// `/Users/<name>/x` shown as `~/x` (the link's folder is on the Mac, so only the usual home shape).
    static func displayDir(_ dir: String) -> String {
        let parts = dir.split(separator: "/", omittingEmptySubsequences: true)
        guard !dir.hasPrefix("~"), parts.count >= 2, parts[0] == "Users" else { return dir }
        return parts.count == 2 ? "~" : "~/" + parts.dropFirst(2).joined(separator: "/")
    }

    /// `<callback>?error=refused`: what the app gets when the owner refuses. Same callback
    /// as an approval, no code; nil if the callback isn't allowed for the app.
    static func refusalURL(for link: PairAppLink) -> URL? {
        guard let rule = rules[link.app], rule.allows(link.callback),
              var c = URLComponents(url: link.callback, resolvingAgainstBaseURL: false) else { return nil }
        c.percentEncodedQuery = "error=refused"
        return c.url
    }

    static func question(for link: PairAppLink, mac: String) -> String {
        "Let \(link.appName) run Claude and Codex in \(displayDir(link.dir)) on \(mac)?"
    }

    static let canDo = [
        "See, start and stop sessions that work in this folder, including ones you started there",
        "Send them messages and files, and answer their questions and approvals",
        "See images they show you",
    ]
    static let cannotDo = [
        "See or touch any other session, project, job or setting",
        "Read files outside those sessions, or register for notifications",
        "Make other tokens or devices",
    ]
    static let footnote = "Approvals also still come to Styrman. You can revoke this any time with `styr devices revoke`."
}

/// The Allow sheet's decision logic, with the Mac call and the opening of the callback
/// injected so it is unit-tested without a connection.
@MainActor @Observable
final class AppPairFlow {
    enum State: Equatable { case asking, working, done, refused, failed(String) }
    private(set) var state: State = .asking
    let link: PairAppLink
    private let approve: (PairAppLink) async throws -> AppPairingCode
    private let open: (URL) -> Void
    private let deny: (PairAppLink) -> Void

    init(link: PairAppLink,
         approve: @escaping (PairAppLink) async throws -> AppPairingCode,
         open: @escaping (URL) -> Void,
         deny: @escaping (PairAppLink) -> Void = { _ in }) {
        self.link = link
        self.approve = approve
        self.open = open
        self.deny = deny
    }

    /// Refuse (Cancel, or the sheet closed while still asking): the app's callback gets
    /// `error=refused` at once, and the Mac is told so it can audit it. Works offline too.
    /// Does nothing once Allow has started.
    func refuse() {
        guard canAllow else { return }
        state = .refused
        if let url = AppPairing.refusalURL(for: link) { open(url) }
        deny(link)
    }

    /// Allow: ask the Mac for the one-time code, then hand it to the app's callback.
    /// Only the first press does anything.
    func allow() async {
        guard state == .asking || { if case .failed = state { return true } else { return false } }() else { return }
        state = .working
        do {
            let code = try await approve(link)
            guard let url = AppPairing.callbackURL(for: link, code: code) else {
                state = .failed("\(link.appName)'s callback is not allowed.")
                return
            }
            state = .done
            open(url)
        } catch is CancellationError {
            state = .asking
        } catch {
            state = .failed(error.localizedDescription)
        }
    }

    var canAllow: Bool { state == .asking || { if case .failed = state { return true } else { return false } }() }

    /// Opens `url` through the system (the app that registered the scheme).
    @MainActor static func systemOpen(_ url: URL) {
        #if canImport(UIKit)
        UIApplication.shared.open(url, options: [:], completionHandler: nil)
        #elseif canImport(AppKit)
        NSWorkspace.shared.open(url)
        #endif
    }
}

/// What a `styrman://form/…` link fills in on the form's run screen.
struct AppLinkPrefill: Equatable {
    let checkout: String
    let values: [String: String]
}

/// What a `styrman://new…` link fills in on the New Session sheet.
struct NewSessionLink: Equatable {
    let agent: AgentKind?
    let dir: String?
    let prompt: String?
}

enum AppLinkFolder {
    static let unknownMessage = "This folder isn't known to Styrman"

    /// The Mac's own spelling of the folder `path` names, if it is exactly one of the folders
    /// the Mac already knows: compared without a trailing slash and by canonical Unicode
    /// (NFC) scalars, so a look-alike spelling doesn't match. A subfolder of a known
    /// folder is not known. Send what this returns, never the link's own text.
    static func match(_ path: String, among known: [String]) -> String? {
        let wanted = key(path)
        return known.first { key($0) == wanted }
    }

    /// The folder to select once the Mac answered a check of `pending` with `resolved`:
    /// the Mac's resolved path when it is `pending` itself or another folder the Mac
    /// already knows (a symlink to a known folder); nil to refuse (it points elsewhere).
    static func accepted(resolved: String, pending: String, known: [String]) -> String? {
        if key(resolved) == key(pending) || isKnown(resolved, among: known) { return resolved }
        return nil
    }

    static func isKnown(_ path: String, among known: [String]) -> Bool {
        match(path, among: known) != nil
    }

    /// NFC scalars with repeated and trailing slashes removed (dot segments are refused
    /// when the link is parsed, so none are collapsed here).
    static func key(_ path: String) -> [UInt32] {
        let parts = path.precomposedStringWithCanonicalMapping.split(separator: "/", omittingEmptySubsequences: true)
        return Array(("/" + parts.joined(separator: "/")).unicodeScalars.map(\.value))
    }
}

/// `lunta://open?id=…(&highlight=…)` in replies: a link that opens Lunta. Only this shape
/// is linked (an explicit list, not any custom scheme).
enum LuntaLink {
    static let scheme = "lunta"

    /// The shape Lunta documents: host `open`, a non-empty `id`, optionally `highlight`, nothing else.
    static func isOpenLink(_ url: URL) -> Bool {
        guard url.scheme?.lowercased() == scheme,
              let c = URLComponents(url: url, resolvingAgainstBaseURL: false),
              c.host?.lowercased() == "open", c.path.isEmpty || c.path == "/",
              c.user == nil, c.password == nil, c.port == nil, c.fragment == nil else { return false }
        let items = c.queryItems ?? []
        guard items.contains(where: { $0.name == "id" && !($0.value ?? "").isEmpty }),
              items.allSatisfy({ ["id", "highlight"].contains($0.name) && ($0.value ?? "").count <= 200 }),
              Set(items.map(\.name)).count == items.count else { return false }
        return true
    }

    /// Opens `url` in Lunta through the system; `completion(false)` if nothing could open it
    /// (Lunta isn't installed). A link that isn't the open shape is ignored.
    @MainActor static func open(_ url: URL, completion: @escaping (Bool) -> Void) {
        guard isOpenLink(url) else { return }
        #if canImport(UIKit)
        UIApplication.shared.open(url, options: [:]) { completion($0) }
        #elseif canImport(AppKit)
        completion(NSWorkspace.shared.open(url))
        #endif
    }

    private nonisolated(unsafe) static let pattern = #/lunta://open\?[A-Za-z0-9._~%&=+:@\/,-]*[A-Za-z0-9_~%=+\/-]/#

    /// The lunta open-links `text` names, in order (trailing punctuation left out).
    static func urls(in text: String) -> [URL] {
        text.matches(of: pattern).filter { text[$0.range.upperBound...].first != "#" }
            .compactMap { URL(string: String($0.output)) }.filter(isOpenLink)
    }

    /// Schemes an explicit Markdown link in a reply may use. Anything else (file:,
    /// javascript:, other custom schemes) is stripped back to text; lunta only in its open shape.
    static let allowedMarkdownSchemes: Set<String> = ["http", "https", "mailto"]

    static func isAllowedMarkdownLink(_ url: URL) -> Bool {
        // A file mention (a Markdown file's path, or the app's own file link) opens in the app,
        // as before; any other path or file: link stays text.
        if FilePreviewRoute.mentionedPath(for: url) != nil { return true }
        guard let s = url.scheme?.lowercased() else { return false }
        return s == scheme ? isOpenLink(url) : allowedMarkdownSchemes.contains(s)
    }

    /// `a` (fresh from the Markdown parser) with its explicit links limited to the allowed schemes.
    static func restricted(_ a: AttributedString) -> AttributedString {
        var out = a
        for run in a.runs {
            if let link = run.link, !isAllowedMarkdownLink(link) {
                out[run.range].link = nil
            }
        }
        return out
    }

    /// `a` with each bare lunta open-link made a link.
    static func linked(_ a: AttributedString) -> AttributedString {
        var out = a
        let plain = String(a.characters)
        guard plain.contains("lunta://") else { return out }
        for m in plain.matches(of: pattern) {
            let r = m.range
            // A fragment makes it a different address than the one we'd link: leave it alone.
            if plain[r.upperBound...].first == "#" { continue }
            guard let url = URL(string: String(plain[r])), isOpenLink(url) else { continue }
            let start = plain.distance(from: plain.startIndex, to: r.lowerBound)
            let length = plain.distance(from: r.lowerBound, to: r.upperBound)
            let lo = out.characters.index(out.startIndex, offsetBy: start)
            let hi = out.characters.index(lo, offsetBy: length)
            guard out[lo..<hi].runs.allSatisfy({ $0.link == nil }) else { continue }
            out[lo..<hi].link = url
        }
        return out
    }
}
