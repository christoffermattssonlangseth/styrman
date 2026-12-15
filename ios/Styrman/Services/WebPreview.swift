import Foundation

struct WebPreviewURL: Identifiable {
    static let scheme = "styr-preview"
    private static let hosts: Set<String> = ["localhost", "127.0.0.1", "[::1]", "0.0.0.0"]
    private static let bareURL = try! NSRegularExpression(
        pattern: #"(?i)(?<![\w/.:@+-])http://(?:localhost|127\.0\.0\.1|\[::1\]|0\.0\.0\.0):[0-9]+[^\s<>"`]*"#
    )
    private static let openingBrackets: [Character: Character] = [")": "(", "]": "[", "}": "{"]
    private let components: URLComponents
    let url: URL
    let port: Int
    var id: URL { url }
    var hostAndPort: String { "\(components.percentEncodedHost ?? "localhost"):\(port)" }
    var resourceURL: URL {
        var address = components
        address.fragment = nil
        return address.url ?? url
    }

    init?(httpURL: URL) {
        guard var parts = URLComponents(url: httpURL, resolvingAgainstBaseURL: true),
              parts.scheme?.lowercased() == "http" else { return nil }
        parts.scheme = Self.scheme
        self.init(parts)
    }

    init?(schemeURL: URL) {
        guard let parts = URLComponents(url: schemeURL, resolvingAgainstBaseURL: true),
              parts.scheme == Self.scheme else { return nil }
        self.init(parts)
    }

    private init?(_ address: URLComponents) {
        var parts = address
        guard let host = parts.percentEncodedHost?.lowercased(), Self.hosts.contains(host),
              parts.user == nil, parts.password == nil,
              let port = parts.port, (1024...65535).contains(port) else { return nil }
        parts.percentEncodedHost = host
        parts.port = port
        if parts.percentEncodedPath.isEmpty { parts.percentEncodedPath = "/" }
        guard let url = parts.url else { return nil }
        self.components = parts
        self.url = url
        self.port = port
    }

    func daemonRequest(for source: URLRequest, base: URL, token: String) throws -> URLRequest {
        let method = source.httpMethod ?? "GET"
        guard method == "GET" || method == "HEAD" else { throw URLError(.unsupportedURL) }
        let target = components.percentEncodedPath + (components.percentEncodedQuery.map { "?" + $0 } ?? "")
        var endpoint = URLComponents(url: base.appending(path: "v1/preview"), resolvingAgainstBaseURL: false)
        endpoint?.queryItems = [
            URLQueryItem(name: "port", value: String(port)),
            URLQueryItem(name: "path", value: target)
        ]
        // The daemon decodes query items as form data, where a literal plus is a space.
        if let encoded = endpoint?.percentEncodedQuery {
            endpoint?.percentEncodedQuery = encoded.replacingOccurrences(of: "+", with: "%2B")
        }
        guard let daemonURL = endpoint?.url else { throw URLError(.badURL) }
        var request = URLRequest(url: daemonURL, cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: 30)
        request.httpMethod = method
        request.httpShouldHandleCookies = false
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        for header in ["Accept", "Accept-Language", "Range", "If-None-Match", "If-Modified-Since"] {
            request.setValue(source.value(forHTTPHeaderField: header), forHTTPHeaderField: header)
        }
        return request
    }

    /// Resolve a daemon-rewritten redirect in the preview origin. A still-absolute
    /// loopback URL is possible for 0.0.0.0, which the daemon leaves in Location.
    func redirected(location: String, portHeader: String?) -> WebPreviewURL? {
        guard let locationURL = URL(string: location), !location.isEmpty,
              !location.contains("\\") else { return nil }
        if locationURL.scheme != nil { return Self(httpURL: locationURL) }
        guard !location.hasPrefix("//") else { return nil }
        var parts = components
        if location.hasPrefix("/") {
            // Preserve a leading /. if the daemon used it to escape a path starting with //.
            guard let path = URLComponents(url: locationURL, resolvingAgainstBaseURL: false) else { return nil }
            parts.percentEncodedPath = path.percentEncodedPath
            parts.percentEncodedQuery = path.percentEncodedQuery
            parts.percentEncodedFragment = path.percentEncodedFragment
        } else {
            guard let resolved = URL(string: location, relativeTo: url)?.absoluteURL,
                  let redirected = URLComponents(url: resolved, resolvingAgainstBaseURL: false) else { return nil }
            parts = redirected
        }
        if let portHeader {
            guard let port = Int(portHeader), (1024...65535).contains(port) else { return nil }
            parts.port = port
        }
        return Self(parts)
    }

    static func daemonError(_ response: HTTPURLResponse, body: Data) -> String? {
        // The daemon adds nosniff to every upstream response, including a site's own 404.
        guard response.value(forHTTPHeaderField: "X-Content-Type-Options") == nil else { return nil }
        if response.statusCode == 404 { return "Update Styrman on the Mac to preview pages" }
        guard response.statusCode >= 400 else { return nil }
        let json = try? JSONDecoder().decode([String: String].self, from: body)
        if let reason = json?["error"] ?? String(data: body, encoding: .utf8), !reason.isEmpty { return reason }
        return "Preview request failed (HTTP \(response.statusCode))."
    }

    /// Add links Markdown misses, preserving the existing style and link destinations.
    static func linked(_ text: AttributedString) -> AttributedString {
        let plain = String(text.characters)
        let hasHTTP = plain.range(of: "http://", options: .caseInsensitive) != nil
        guard hasHTTP || plain.range(of: "localhost:", options: .caseInsensitive) != nil else { return text }
        var result = text
        for run in text.runs where run.link == nil && run.inlinePresentationIntent?.contains(.code) == true {
            let code = String(text[run.range].characters)
            let address = code.lowercased().hasPrefix("localhost:") ? "http://" + code : code
            guard !code.contains(where: \.isWhitespace), let http = URL(string: address),
                  Self(httpURL: http) != nil,
                  address == code || (http.path.isEmpty && http.query == nil && http.fragment == nil) else { continue }
            result[run.range].link = http
        }
        guard hasHTTP else { return result }
        for match in bareURL.matches(in: plain, range: NSRange(plain.startIndex..., in: plain)) {
            guard let range = Range(match.range, in: plain) else { continue }
            var address = plain[range]
            while let last = address.last {
                if ".,;:!?".contains(last) {
                    address.removeLast()
                } else if let open = openingBrackets[last],
                          address.filter({ $0 == last }).count > address.filter({ $0 == open }).count {
                    address.removeLast()
                } else {
                    break
                }
            }
            guard let http = URL(string: String(address)), Self(httpURL: http) != nil,
                  let lo = AttributedString.Index(address.startIndex, within: text),
                  let hi = AttributedString.Index(address.endIndex, within: text),
                  result[lo..<hi].runs.allSatisfy({
                      $0.link == nil && $0.inlinePresentationIntent?.contains(.code) != true
                  }) else { continue }
            result[lo..<hi].link = http
        }
        return result
    }
}

/// Keep every daemon request on /v1/preview. The scheme handler interprets
/// Location against the development server's address, away from the daemon API.
final class WebPreviewRedirectDelegate: NSObject, URLSessionTaskDelegate {
    func urlSession(_ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
                    newRequest request: URLRequest, completionHandler: @escaping @Sendable (URLRequest?) -> Void) {
        completionHandler(nil)
    }
}
