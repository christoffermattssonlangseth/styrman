import Foundation
import Testing
@testable import Styrman

@MainActor
struct AppLinkTests {
    private func parse(_ s: String) -> Result<AppLink, AppLinkError>? {
        AppLink.parse(URL(string: s)!)
    }

    @Test func formLinkWithFields() throws {
        let link = try #require(parse("styrman://form/microscopy?checkout=/work/lab&dataset=/work/lab/data&title=Hello%20there&limit=3"))
        #expect(link == .success(.form(slug: "microscopy", checkout: "/work/lab",
                                       values: ["dataset": "/work/lab/data", "title": "Hello there", "limit": "3"])))
    }

    @Test func formLinkNeedsCheckout() throws {
        guard case .failure(let error) = try #require(parse("styrman://form/microscopy?limit=3")) else {
            Issue.record("expected a failure"); return
        }
        #expect(error.message.contains("checkout"))
        guard case .failure = try #require(parse("styrman://form/microscopy?checkout=relative/path")) else {
            Issue.record("a relative checkout must fail"); return
        }
        // No slug, or a path that isn't a form's: not our link, ignored.
        #expect(parse("styrman://form/?checkout=/work/lab") == nil)
        #expect(parse("styrman://form/a/b?checkout=/work/lab") == nil)
    }

    @Test func formFieldTooLongIsRefused() throws {
        let long = String(repeating: "a", count: AppLink.fieldLimit + 1)
        guard case .failure(let error) = try #require(parse("styrman://form/x?checkout=/w&title=\(long)")) else {
            Issue.record("expected a failure"); return
        }
        #expect(error.message.contains("title"))
        let ok = String(repeating: "a", count: AppLink.fieldLimit)
        #expect(try #require(parse("styrman://form/x?checkout=/w&title=\(ok)")) == .success(.form(slug: "x", checkout: "/w", values: ["title": ok])))
    }

    @Test func firstDuplicateWins() throws {
        #expect(try #require(parse("styrman://form/x?checkout=/w&a=1&a=2")) == .success(.form(slug: "x", checkout: "/w", values: ["a": "1"])))
    }

    @Test func newSessionLink() throws {
        let link = try #require(parse("styrman://new?agent=codex&dir=/Users/me/work/app&prompt=Fix%20the%20bug%20%26%20test"))
        #expect(link == .success(.newSession(agent: .codex, dir: "/Users/me/work/app", prompt: "Fix the bug & test")))
        #expect(try #require(parse("styrman://new")) == .success(.newSession(agent: nil, dir: nil, prompt: nil)))
    }

    @Test func newSessionRefusesUnknownAgentAndLongPrompt() throws {
        guard case .failure(let agentError) = try #require(parse("styrman://new?agent=gemini&dir=/w")) else {
            Issue.record("expected a failure"); return
        }
        #expect(agentError.message.contains("Unknown agent"))
        let long = String(repeating: "p", count: AppLink.promptLimit + 1)
        guard case .failure(let promptError) = try #require(parse("styrman://new?agent=claude&prompt=\(long)")) else {
            Issue.record("expected a failure"); return
        }
        #expect(promptError.message.contains("4000"))
        let fits = String(repeating: "p", count: AppLink.promptLimit)
        #expect(try #require(parse("styrman://new?prompt=\(fits)")) == .success(.newSession(agent: nil, dir: nil, prompt: fits)))
        guard case .failure = try #require(parse("styrman://new?dir=relative")) else {
            Issue.record("a relative dir must fail"); return
        }
    }

    @Test func otherLinksAreNotOurs() throws {
        #expect(parse("styrman://session/abc") == nil)
        #expect(parse("styrman://pair?v=1&url=x&code=y") == nil)
        #expect(parse("styrman://unknown/thing") == nil)
        #expect(parse("https://example.com/new?agent=claude") == nil)
        // A path after `new` is an unknown path: ignored.
        #expect(parse("styrman://new/extra?agent=claude") == nil)
    }

    @Test func hiddenCharactersAreRefused() throws {
        for bad in ["%E2%80%AE", "%E2%80%8B", "%E2%81%A6", "%00", "%EF%BB%BF"] {
            guard case .failure(let error) = try #require(parse("styrman://new?prompt=run%20this\(bad)ok")) else {
                Issue.record("hidden character \(bad) must fail"); return
            }
            #expect(error.message.contains("hidden"))
            guard case .failure = try #require(parse("styrman://form/x?checkout=/w&note=a\(bad)b")) else {
                Issue.record("hidden character in a field must fail"); return
            }
        }
        // Newlines and tabs are fine in a prompt.
        #expect(try #require(parse("styrman://new?prompt=a%0Ab%09c")) == .success(.newSession(agent: nil, dir: nil, prompt: "a\nb\tc")))
    }

    @Test func lengthCountsScalarsNotGraphemes() throws {
        let marks = "e" + String(repeating: "\u{0301}", count: AppLink.promptLimit)
        #expect(marks.count == 1)
        let encoded = marks.addingPercentEncoding(withAllowedCharacters: .alphanumerics)!
        guard case .failure = try #require(parse("styrman://new?prompt=\(encoded)")) else {
            Issue.record("combining marks must count"); return
        }
    }

    @Test func dotSegmentsAreRefused() throws {
        for dir in ["/a/../b", "/a/./b", "/.."] {
            guard case .failure = try #require(parse("styrman://new?dir=\(dir)")) else {
                Issue.record("\(dir) must fail"); return
            }
        }
        guard case .failure = try #require(parse("styrman://form/x?checkout=/w/../v")) else {
            Issue.record("a checkout with .. must fail"); return
        }
    }

    @Test func oddFieldNamesAreIgnoredNotEchoed() throws {
        let longName = String(repeating: "n", count: 5000)
        let link = try #require(parse("styrman://form/x?checkout=/w&\(longName)=\(String(repeating: "v", count: 5000))&ok=1&bad%E2%80%AEname=2"))
        #expect(link == .success(.form(slug: "x", checkout: "/w", values: ["ok": "1"])))
    }

    @Test func folderMatchUsesCanonicalUnicodeAndReturnsTheMacsSpelling() {
        let decomposed = "/Users/me/Caf\u{0065}\u{0301}"
        let composed = "/Users/me/Caf\u{00E9}"
        #expect(AppLinkFolder.match(decomposed, among: [composed]) == composed)
        #expect(AppLinkFolder.match("/Users/me/Cafe", among: [composed]) == nil)
        #expect(AppLinkFolder.match("/Users//me/lab/", among: ["/Users/me/lab"]) == "/Users/me/lab")
    }

    @Test func aSymlinkToAKnownFolderIsAcceptedAndOneToElsewhereRefused() {
        let known = ["/Users/me/work/app", "/Users/me/lab"]
        // Resolves to itself.
        #expect(AppLinkFolder.accepted(resolved: "/Users/me/lab", pending: "/Users/me/lab/", known: known) == "/Users/me/lab")
        // A link to the folder already shown, which the Mac knows.
        #expect(AppLinkFolder.accepted(resolved: "/Users/me/work/app", pending: "/Users/me/shortcut", known: known) == "/Users/me/work/app")
        // A link that points somewhere the Mac doesn't know is refused.
        #expect(AppLinkFolder.accepted(resolved: "/etc", pending: "/Users/me/shortcut", known: known) == nil)
        #expect(AppLinkFolder.accepted(resolved: "/Users/me/work/app/sub", pending: "/Users/me/shortcut", known: known) == nil)
    }

    @Test func knownFolderIsAnExactMatch() {
        let known = ["/Users/me/work/app", "/Users/me/lab/"]
        #expect(AppLinkFolder.isKnown("/Users/me/work/app", among: known))
        #expect(AppLinkFolder.isKnown("/Users/me/work/app/", among: known))
        #expect(AppLinkFolder.isKnown("/Users/me/lab", among: known))
        #expect(!AppLinkFolder.isKnown("/Users/me/work/app/sub", among: known))
        #expect(!AppLinkFolder.isKnown("/etc", among: known))
    }
}

@MainActor
struct LuntaLinkTests {
    private func url(_ s: String) -> URL { URL(string: s)! }

    @Test func openShape() {
        #expect(LuntaLink.isOpenLink(url("lunta://open?id=abc123")))
        #expect(LuntaLink.isOpenLink(url("lunta://open?id=abc123&highlight=h9")))
        #expect(!LuntaLink.isOpenLink(url("lunta://open")))
        #expect(!LuntaLink.isOpenLink(url("lunta://open?id=")))
        #expect(!LuntaLink.isOpenLink(url("lunta://delete?id=abc")))
        #expect(!LuntaLink.isOpenLink(url("lunta://open?id=abc&run=rm")))
        #expect(!LuntaLink.isOpenLink(url("lunta://open?id=a&id=b")))
        #expect(!LuntaLink.isOpenLink(url("other://open?id=abc")))
    }

    @Test func bareLinkInTextBecomesLink() throws {
        let text = ReplyText.inlineProse("See lunta://open?id=abc123&highlight=h9. Then continue.")
        let links = text.runs.compactMap(\.link)
        #expect(links == [url("lunta://open?id=abc123&highlight=h9")])
        #expect(LuntaLink.urls(in: "a lunta://open?id=x1, b lunta://open?id=y2.") == [url("lunta://open?id=x1"), url("lunta://open?id=y2")])
    }

    @Test func otherLuntaAddressesAreNotLinked() {
        let bare = ReplyText.inlineProse("Try lunta://delete?id=abc or lunta://open?id=a&x=1")
        #expect(bare.runs.compactMap(\.link).isEmpty)
        // A Markdown link to a lunta address that isn't the open shape is dropped to text.
        let md = ReplyText.inlineProse("[wipe](lunta://wipe?all=1) and [paper](lunta://open?id=p1)")
        #expect(md.runs.compactMap(\.link) == [url("lunta://open?id=p1")])
    }

    @Test func fragmentLinksAreLeftAlone() {
        let text = ReplyText.inlineProse("See lunta://open?id=abc#frag and lunta://open?id=ok1")
        #expect(text.runs.compactMap(\.link) == [url("lunta://open?id=ok1")])
        #expect(LuntaLink.urls(in: "lunta://open?id=abc#frag").isEmpty)
    }

    @Test func markdownLinksKeepOnlyAllowedSchemes() {
        let md = "[a](file:///etc/passwd) [b](javascript:alert(1)) [c](styrman-file://open?path=/x) [d](custom://x) [e](https://example.com) [f](mailto:a@b.se)"
        let links = ReplyText.inlineProse(md).runs.compactMap(\.link)
        // The app's own file link opens a read-only preview from the Mac, as before.
        #expect(links == [url("styrman-file://open?path=/x"), url("https://example.com"), url("mailto:a@b.se")])
    }

    @Test func plainSchemesStayAsTheyWere() {
        let text = ReplyText.inlineProse("[docs](https://example.com/x) and custom://thing")
        #expect(text.runs.compactMap(\.link) == [url("https://example.com/x")])
    }

    @Test func markdownFileMentionsStayLinked() {
        let text = ReplyText.inlineProse("[notes](/Users/me/work/notes.md) and [pw](file:///etc/passwd) and [x](javascript:alert(1))")
        #expect(text.runs.compactMap(\.link) == [url("/Users/me/work/notes.md")])
    }
}
