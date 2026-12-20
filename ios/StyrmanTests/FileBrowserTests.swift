import Foundation
import Testing
@testable import Styrman

@MainActor
struct FileBrowserTests {
    @Test func decodesTheMacsListing() throws {
        let json = """
        {"path":"/Users/a/harbor","home":"/Users/a","root":"/Users/a","parent":"/Users/a","git_branch":"main",
         "entries":[{"name":"src","kind":"dir","size":0,"modified_ms":1,"git":"modified"},
                    {"name":".env","kind":"file","size":7,"modified_ms":2,"blocked":true},
                    {"name":"out","kind":"dir","size":0,"modified_ms":3,"link":true}],
         "total":3,"offset":0,"more":false,"truncated":false}
        """
        let l = try DaemonConnection.filesDecoder.decode(FileListing.self, from: Data(json.utf8))
        #expect(l.gitBranch == "main")
        #expect(l.entries[0].git == .modified && l.entries[0].isDir)
        #expect(l.entries[1].isBlocked && l.entries[1].symbol == "lock.doc")
        #expect(l.entries[2].link == true)
    }

    @Test func mentionsAreRelativeToTheSessionFolder() {
        #expect(FileReference.mention("/Users/a/harbor/src/x.rs", sessionFolder: "/Users/a/harbor") == "@src/x.rs ")
        #expect(FileReference.mention("/Users/a/harbor/src/x.rs", sessionFolder: "/Users/a/harbor/") == "@src/x.rs ")
        #expect(FileReference.mention("/Users/a/harborage/x.rs", sessionFolder: "/Users/a/harbor") == "/Users/a/harborage/x.rs ")
        #expect(FileReference.mention("/Users/a/my notes.md", sessionFolder: nil) == "\"/Users/a/my notes.md\" ")
    }

    @Test func breadcrumbStartsAtTheRoot() {
        let c = FileBrowserView.crumbs(path: "/Users/a/harbor/src", root: "/Users/a", home: "/Users/a")
        #expect(c.map(\.name) == ["Home", "harbor", "src"])
        #expect(c.last?.path == "/Users/a/harbor/src")
        let w = FileBrowserView.crumbs(path: "/Users/a/ws/x", root: "/Users/a/ws", home: "/Users/a")
        #expect(w.map(\.name) == ["ws", "x"])
    }

    @Test func parsesCSV() {
        let rows = CSVTable.parse("a,b,c\n1,\"two, too\",3\r\n4,\"say \"\"hi\"\"\",\n")
        #expect(rows == [["a", "b", "c"], ["1", "two, too", "3"], ["4", "say \"hi\"", ""]])
        #expect(CSVTable.parse("x\ty\n1\t2", separator: "\t") == [["x", "y"], ["1", "2"]])
        #expect(CSVTable.parse("a\nb\nc\n", limit: 2).count == 2)
    }

    @Test func kindsAndColouring() {
        #expect(FileKind.of(name: "a.md") == .markdown)
        #expect(FileKind.of(name: "a.rs") == .code)
        #expect(FileKind.of(name: "data.tsv") == .csv)
        #expect(FileKind.of(name: "Makefile", mime: "text/plain") == .text)
        #expect(FileKind.of(name: "blob", mime: "application/octet-stream") == .other)
        let code = "let x = \"hi\" // note\nfn main() { 42 }"
        let colored = SyntaxColor.highlight(code, name: "a.rs")
        #expect(String(colored.characters) == code)
        #expect(colored.runs.count > 3)
        #expect(SyntaxColor.highlight(code, name: "a.unknown").runs.count == 1)
    }

    @Test func routesMarkdownFilesAndPDFs() {
        #expect(FilePreviewRoute(URL(fileURLWithPath: "/tmp/notes.md")) == .markdown)
        #expect(FilePreviewRoute(URL(fileURLWithPath: "/tmp/notes.MARKDOWN")) == .markdown)
        #expect(FilePreviewRoute(URL(fileURLWithPath: "/tmp/report.pdf")) == .quickLook)
        #expect(FilePreviewRoute.mentionedPath(for: URL(string: "docs/field%20notes.md")!) == "docs/field notes.md")
        #expect(FilePreviewRoute.mentionedPath(for: URL(string: "https://example.com/notes.md")!) == nil)
    }

    @Test func markdownHeadingsInlineStylesListsAndTables() {
        let blocks = MarkdownDocument.blocks("""
        # Title
        Intro with **bold**, *italic* and `code`.

        ## Part
        - one
        * two
        3. three
        > a quote

        | Name | Value |
        | --- | --- |
        | **One** | 1 |

        Item | Status
        --- | ---
        Two | Ready

        ```text
        # not a heading
        - not a bullet
        | not | a table |
        | --- | --- |
        ```
        #hashtag
        """)
        #expect(blocks == [
            .heading(1, "Title"),
            .paragraph("Intro with **bold**, *italic* and `code`."),
            .heading(2, "Part"),
            .listItem(indent: "", marker: "•", text: "one"),
            .listItem(indent: "", marker: "•", text: "two"),
            .listItem(indent: "", marker: "3.", text: "three"),
            .quote("a quote"),
            .table(header: ["Name", "Value"], rows: [["**One**", "1"]]),
            .table(header: ["Item", "Status"], rows: [["Two", "Ready"]]),
            .code("# not a heading\n- not a bullet\n| not | a table |\n| --- | --- |"),
            .paragraph("#hashtag"),
        ])
        let inline = ReplyText.inlineProse("**bold** *italic* `code`")
        #expect(inline.runs.contains { $0.inlinePresentationIntent?.contains(.stronglyEmphasized) == true })
        #expect(inline.runs.contains { $0.inlinePresentationIntent?.contains(.emphasized) == true })
        #expect(inline.runs.contains { $0.inlinePresentationIntent?.contains(.code) == true })
    }

    @Test func demoHasFiles() async throws {
        let connection = DemoConnection.machines().current
        let home = try await connection.listFiles("")
        #expect(home.entries.map(\.name) == ["beacon", "harbor", "notes.md"])
        let harbor = try await connection.listFiles("/Users/demo/harbor", hidden: true)
        #expect(harbor.entries.contains { $0.name == ".env" && $0.isBlocked })
        #expect(harbor.entries.first { $0.name == "target" }?.git == .ignored)
        let src = try await connection.readFile("/Users/demo/harbor/src/upload.rs")
        #expect(src.kind == .code && src.text.contains("MAX_ATTEMPTS"))
        let png = try await connection.readFile("/Users/demo/harbor/figures/retries.png")
        #expect(png.kind == .image && !png.data.isEmpty)
        await #expect(throws: (any Error).self) { try await connection.readFile("/Users/demo/harbor/.env") }
        await #expect(throws: (any Error).self) { try await connection.listFiles("/etc") }
    }
}
