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
        guard case .failure = try #require(parse("styrman://form/?checkout=/work/lab")) else {
            Issue.record("a form link without a slug must fail"); return
        }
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
        // A path after `new` is not the link's shape: refused, not opened prefilled.
        guard case .failure = try #require(parse("styrman://new/extra?agent=claude")) else {
            Issue.record("a path after new must fail"); return
        }
    }

    @Test func knownFolderIsAnExactMatch() {
        let known = ["/Users/me/work/app", "/Users/me/lab/"]
        #expect(AppLinkFolder.isKnown("/Users/me/work/app", among: known))
        #expect(AppLinkFolder.isKnown("/Users/me/work/app/", among: known))
        #expect(AppLinkFolder.isKnown("/Users/me/lab", among: known))
        #expect(!AppLinkFolder.isKnown("/Users/me/work/app/sub", among: known))
        #expect(!AppLinkFolder.isKnown("/Users/me/work/../secret", among: known))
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

    @Test func plainSchemesStayAsTheyWere() {
        let text = ReplyText.inlineProse("[docs](https://example.com/x) and custom://thing")
        #expect(text.runs.compactMap(\.link) == [url("https://example.com/x")])
    }
}
