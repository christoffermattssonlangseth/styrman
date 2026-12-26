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
        default: return nil
        }
    }

    private static func parseForm(path: String, params: [String: String], order: [String]) -> Result<AppLink, AppLinkError> {
        let parts = path.split(separator: "/", omittingEmptySubsequences: true)
        guard parts.count == 1 else { return .failure(.init(message: "This link doesn't name a form.")) }
        let slug = String(parts[0])
        guard slug.count <= 200, slug.allSatisfy({ $0.isLetter || $0.isNumber || "-_.".contains($0) }) else {
            return .failure(.init(message: "This link doesn't name a form."))
        }
        guard let checkout = params["checkout"], !checkout.isEmpty else {
            return .failure(.init(message: "This link doesn't say which folder the form is in (checkout)."))
        }
        if let problem = pathProblem(checkout, name: "checkout") { return .failure(problem) }
        var values: [String: String] = [:]
        for name in order where name != "checkout" {
            let value = params[name] ?? ""
            if value.count > fieldLimit {
                return .failure(.init(message: "“\(name)” is longer than \(fieldLimit) characters, so this link was not opened."))
            }
            values[name] = value
        }
        return .success(.form(slug: slug, checkout: checkout, values: values))
    }

    private static func parseNew(path: String, params: [String: String]) -> Result<AppLink, AppLinkError> {
        guard path.isEmpty || path == "/" else { return .failure(.init(message: "This link isn't one Styrman opens.")) }
        var agent: AgentKind?
        if let raw = params["agent"], !raw.isEmpty {
            switch raw.lowercased() {
            case "claude": agent = .claude
            case "codex": agent = .codex
            default: return .failure(.init(message: "Unknown agent “\(raw.prefix(40))”: use claude or codex."))
            }
        }
        var dir: String?
        if let raw = params["dir"], !raw.isEmpty {
            if let problem = pathProblem(raw, name: "dir") { return .failure(problem) }
            dir = raw
        }
        var prompt: String?
        if let raw = params["prompt"], !raw.isEmpty {
            if raw.count > promptLimit {
                return .failure(.init(message: "The prompt is longer than \(promptLimit) characters, so this link was not opened."))
            }
            prompt = raw
        }
        return .success(.newSession(agent: agent, dir: dir, prompt: prompt))
    }

    private static func pathProblem(_ path: String, name: String) -> AppLinkError? {
        if path.count > fieldLimit {
            return .init(message: "“\(name)” is longer than \(fieldLimit) characters, so this link was not opened.")
        }
        if !path.hasPrefix("/") {
            return .init(message: "“\(name)” must be an absolute folder path.")
        }
        return nil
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

    /// Whether `path` is exactly one of the folders the Mac already knows (compared without
    /// a trailing slash). A subfolder of a known folder is not known.
    static func isKnown(_ path: String, among known: [String]) -> Bool {
        let wanted = normalized(path)
        return known.contains { normalized($0) == wanted }
    }

    static func normalized(_ path: String) -> String {
        var p = (path as NSString).standardizingPath
        while p.count > 1, p.hasSuffix("/") { p.removeLast() }
        return p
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
        text.matches(of: pattern).compactMap { URL(string: String($0.output)) }.filter(isOpenLink)
    }

    /// `a` with each bare lunta open-link made a link, and a Markdown link to any other
    /// lunta address stripped back to text (it isn't on the list).
    static func linked(_ a: AttributedString) -> AttributedString {
        var out = a
        for run in a.runs {
            if let link = run.link, link.scheme?.lowercased() == scheme, !isOpenLink(link) {
                out[run.range].link = nil
            }
        }
        let plain = String(a.characters)
        guard plain.contains("lunta://") else { return out }
        for m in plain.matches(of: pattern) {
            let r = m.range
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
