import Foundation
import Testing
@testable import Styrman

@Suite struct WebPreviewTests {
    @Test(arguments: [
        "http://localhost:3000", "http://127.0.0.1:1024/", "http://[::1]:5173/index.html",
        "http://0.0.0.0:65535/path", "HTTP://LOCALHOST:8080/path"
    ])
    func recognizesLocalHTTP(_ address: String) throws {
        let http = try #require(URL(string: address))
        let preview = try #require(WebPreviewURL(httpURL: http))
        #expect(preview.url.scheme == WebPreviewURL.scheme)
        #expect(preview.url.port == http.port)
        #expect(WebPreviewURL(schemeURL: preview.url)?.url == preview.url)
    }

    @Test(arguments: [
        "http://localhost", "http://localhost:0", "http://localhost:1023", "http://localhost:65536",
        "https://localhost:3000", "http://localhost.example.com:3000/", "http://127.0.0.2:3000/",
        "http://[::2]:3000", "http://[::ffff:127.0.0.1]:3000", "http://localhost.:3000/",
        "http://localhost@other.example:3000/", "http://user:pass@localhost:3000/", "http://other.example:3000/",
        "styr-preview://localhost:3000/"
    ])
    func leavesOtherLinksToTheSystem(_ address: String) throws {
        let url = try #require(URL(string: address))
        #expect(WebPreviewURL(httpURL: url) == nil)
    }

    @Test @MainActor func preparesReplyLinksWithoutReplacingExistingLinks() {
        let source = "Open http://localhost:3000 or (http://[::1]:5173/ui). Try `localhost:4444` or `http://0.0.0.0:5555/ui`. "
            + "See [website](https://example.com) and `curl http://localhost:3000`."
        let text = ReplyText.inlineProse(source, commands: true)
        let links = text.runs.compactMap(\.link)
        #expect(links.compactMap { WebPreviewURL(httpURL: $0)?.port } == [3000, 5173, 4444, 5555])
        #expect(links.contains(URL(string: "https://example.com")!))
        #expect(links.compactMap(InlineCommand.text(for:)) == ["curl http://localhost:3000"])
        #expect(String(text.characters).contains("(http://[::1]:5173/ui)."))
    }

    @Test func preservesEncodedPathAndQueryAndKeepsBearerInHeaders() throws {
        let http = try #require(URL(string: "http://[::1]:4321/caf%C3%A9%2Fname?term=a+b&value=%26%3D&empty=#section"))
        let preview = try #require(WebPreviewURL(httpURL: http))
        let base = try #require(URL(string: "https://mac.example"))
        let token = "test-preview-token"
        var source = URLRequest(url: preview.url)
        source.httpMethod = "HEAD"
        source.setValue("bytes=1-9", forHTTPHeaderField: "Range")
        source.setValue("page-value", forHTTPHeaderField: "Authorization")
        source.setValue("page-cookie", forHTTPHeaderField: "Cookie")
        let request = try preview.daemonRequest(for: source, base: base, token: token)
        let daemonURL = try #require(request.url)
        let components = try #require(URLComponents(url: daemonURL, resolvingAgainstBaseURL: false))
        #expect(daemonURL.path == "/v1/preview")
        #expect(daemonURL.host == base.host)
        #expect(components.queryItems == [
            URLQueryItem(name: "port", value: "4321"),
            URLQueryItem(name: "path", value: "/caf%C3%A9%2Fname?term=a+b&value=%26%3D&empty=")
        ])
        #expect(components.percentEncodedQuery?.contains("+") == false)
        #expect(daemonURL.fragment == nil)
        #expect(preview.url.fragment == "section")
        #expect(request.httpMethod == "HEAD")
        #expect(request.value(forHTTPHeaderField: "Range") == "bytes=1-9")
        #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer \(token)")
        #expect(request.value(forHTTPHeaderField: "Cookie") == nil)
        #expect([preview.url, daemonURL].allSatisfy { !$0.absoluteString.contains(token) })
    }

    @Test func defaultsToRootAndRejectsMethodsOutsideTheDaemonContract() throws {
        let url = try #require(URL(string: "http://0.0.0.0:3000?x="))
        let preview = try #require(WebPreviewURL(httpURL: url))
        let base = try #require(URL(string: "http://mac.example:4321"))
        var source = URLRequest(url: preview.url)
        let request = try preview.daemonRequest(for: source, base: base, token: "secret")
        #expect(request.httpMethod == "GET")
        #expect(request.url.flatMap { URLComponents(url: $0, resolvingAgainstBaseURL: false) }?
            .queryItems?.last?.value == "/?x=")
        source.httpMethod = "POST"
        #expect(throws: URLError.self) { try preview.daemonRequest(for: source, base: base, token: "secret") }
    }

    @Test func mapsLoopbackRedirectsAndKeepsOtherDestinationsOutOfTheProxy() throws {
        let url = try #require(URL(string: "http://localhost:3000/dir/page"))
        let preview = try #require(WebPreviewURL(httpURL: url))
        let samePort = preview.redirected(location: "/new?x=a%2Bb", portHeader: nil)
        #expect(samePort?.url.absoluteString == "styr-preview://localhost:3000/new?x=a%2Bb")
        let otherPort = preview.redirected(location: "/new?q=a%26b", portHeader: "4000")
        #expect(otherPort?.url.absoluteString == "styr-preview://localhost:4000/new?q=a%26b")
        #expect(preview.redirected(location: "/.//path", portHeader: nil)?.url.absoluteString
                == "styr-preview://localhost:3000/.//path")
        #expect(preview.redirected(location: "http://0.0.0.0:5000/new", portHeader: nil)?.url.absoluteString
                == "styr-preview://0.0.0.0:5000/new")
        #expect(preview.redirected(location: "/new", portHeader: "80") == nil)
        #expect(preview.redirected(location: "https://example.com/new", portHeader: nil) == nil)
        #expect(preview.redirected(location: "//example.com/new", portHeader: "4000") == nil)
    }

    @Test func preservesSite404AndShowsDaemonErrors() throws {
        let endpoint = try #require(URL(string: "http://mac.example/v1/preview"))
        func response(_ status: Int, _ headers: [String: String] = [:]) throws -> HTTPURLResponse {
            try #require(HTTPURLResponse(url: endpoint, statusCode: status, httpVersion: nil, headerFields: headers))
        }
        #expect(WebPreviewURL.daemonError(try response(404), body: Data()) == "Update Styrman on the Mac to preview pages")
        #expect(WebPreviewURL.daemonError(try response(404, ["x-content-type-options": "nosniff"]), body: Data()) == nil)
        #expect(WebPreviewURL.daemonError(try response(403), body: Data(#"{"error":"only the owner can preview ports"}"#.utf8))
                == "only the owner can preview ports")
        #expect(WebPreviewURL.daemonError(try response(502), body: Data("nothing is listening on port 3000".utf8))
                == "nothing is listening on port 3000")
    }
}
