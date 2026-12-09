#if canImport(UIKit)
import UIKit

/// A small made-up home for the demo's file browser (`/v1/files`, `/v1/files/read`).
@MainActor
enum DemoFiles {
    static let home = "/Users/demo"

    private enum Node {
        case dir([String: Node])
        case file(() -> Data, git: FileEntry.GitMark? = nil, blocked: Bool = false)
    }

    private static let minute: Int64 = 60_000
    private static let now = Int64(Date.now.timeIntervalSince1970 * 1000)

    private static func text(_ s: String, git: FileEntry.GitMark? = nil) -> Node {
        .file({ Data(s.utf8) }, git: git)
    }

    private static let tree: Node = .dir([
        "harbor": .dir([
            "README.md": text("""
            # Harbor

            Uploads photos from the field kit to the lab, **retrying** when the network drops.

            ## Retries

            | Attempt | Delay |
            |---|---|
            | 1 | 1 s |
            | 2 | 2 s |
            | 5 | 15 s at most |

            - Failed uploads stay in the queue.
            - `cargo test` runs the retry tests.
            """),
            "Cargo.toml": text("""
            [package]
            name = "harbor"
            version = "0.4.0"
            edition = "2024"

            [dependencies]
            tokio = { version = "1", features = ["full"] }
            """),
            "src": .dir([
                "upload.rs": text("""
                use std::time::Duration;

                /// Retries stop after this many attempts.
                pub const MAX_ATTEMPTS: u32 = 5;

                pub fn delay(attempt: u32) -> Duration {
                    // Doubles each time, never above 15 seconds.
                    let secs = 1u64 << attempt.min(4);
                    Duration::from_secs(secs.min(15))
                }

                pub fn should_retry(attempt: u32, status: u16) -> bool {
                    attempt < MAX_ATTEMPTS && (status == 0 || status >= 500)
                }
                """, git: .modified),
                "retry.rs": text("""
                use crate::upload::{delay, MAX_ATTEMPTS};

                #[test]
                fn delays_stay_below_fifteen_seconds() {
                    for attempt in 0..MAX_ATTEMPTS {
                        assert!(delay(attempt).as_secs() <= 15, "attempt {attempt}");
                    }
                }
                """, git: .new),
                "lib.rs": text("pub mod upload;\n"),
            ]),
            "data": .dir([
                "uploads.csv": text("""
                day,uploaded,retried,dropped
                Mon,412,31,2
                Tue,398,12,0
                Wed,455,48,5
                Thu,430,20,1
                Fri,389,9,0
                """, git: .modified),
            ]),
            "figures": .dir(["retries.png": .file({ chart() })]),
            "docs": .dir(["design.pdf": .file({ pdf() })]),
            "target": .dir([:]),
            ".env": .file({ Data() }, blocked: true),
        ]),
        "beacon": .dir([
            "README.md": text("# Beacon\n\nShows when the field kit is offline.\n"),
            "Package.swift": text("// swift-tools-version: 6.0\nimport PackageDescription\n"),
        ]),
        "notes.md": text("# Notes\n\n- Ask about the retry cap\n- Check the offline banner copy\n"),
    ])

    private static func gitIgnored(_ name: String) -> FileEntry.GitMark? { name == "target" ? .ignored : nil }

    private static func node(at path: String) -> Node? {
        guard path == home || path.hasPrefix(home + "/") else { return nil }
        var at = tree
        for part in path.dropFirst(home.count).split(separator: "/") {
            guard case .dir(let children) = at, let next = children[String(part)] else { return nil }
            at = next
        }
        return at
    }

    private static func failure(_ status: Int, _ message: String) -> (Data, Int) {
        ((try? JSONEncoder().encode(["error": message])) ?? Data(), status)
    }

    static func respond(_ path: String, query: [URLQueryItem]) -> (Data, Int) {
        let value = { (name: String) in query.first { $0.name == name }?.value }
        var target = value("path") ?? ""
        if target.isEmpty || target == "~" { target = home }
        if target.hasPrefix("~/") { target = home + target.dropFirst(1) }
        while target.count > 1 && target.hasSuffix("/") { target.removeLast() }
        guard let found = node(at: target) else { return failure(404, "it doesn't exist (or was moved)") }
        switch (path, found) {
        case ("v1/files", .dir(let children)):
            let hidden = value("hidden") == "true"
            let entries = children.sorted(by: { $0.key < $1.key })
                .filter { hidden || !$0.key.hasPrefix(".") }
                .enumerated()
                .map { i, kv -> FileEntry in
                    switch kv.value {
                    case .dir:
                        return FileEntry(name: kv.key, kind: .dir, size: 0, modifiedMs: now - Int64(i + 2) * 7 * minute,
                                         git: gitIgnored(kv.key))
                    case .file(let data, let git, let blocked):
                        return FileEntry(name: kv.key, kind: .file, size: Int64(blocked ? 64 : data().count),
                                         modifiedMs: now - Int64(i + 1) * 3 * minute, git: git,
                                         blocked: blocked ? true : nil)
                    }
                }
                .sorted { ($0.isDir ? 0 : 1, $0.name.lowercased()) < ($1.isDir ? 0 : 1, $1.name.lowercased()) }
            let listing = FileListing(path: target, home: home, root: home,
                                      parent: target == home ? nil : (target as NSString).deletingLastPathComponent,
                                      gitBranch: target.hasPrefix(home + "/harbor") ? "main" : nil,
                                      entries: entries, total: entries.count, offset: 0, more: false, truncated: false)
            let encoder = JSONEncoder()
            encoder.keyEncodingStrategy = .convertToSnakeCase
            return ((try? encoder.encode(listing)) ?? Data(), 200)
        case ("v1/files/read", .file(let data, _, let blocked)):
            if blocked { return failure(403, "not shown for safety: it may hold passwords or keys") }
            return (data(), 200)
        case ("v1/files", .file):
            return failure(400, "that's a file, not a folder")
        default:
            return failure(400, "that's a folder")
        }
    }

    /// A small bar chart of retries per day.
    private static func chart() -> Data {
        let size = CGSize(width: 640, height: 400)
        let values: [CGFloat] = [31, 12, 48, 20, 9]
        return UIGraphicsImageRenderer(size: size).pngData { ctx in
            UIColor(red: 0.98, green: 0.976, blue: 0.96, alpha: 1).setFill()
            ctx.fill(CGRect(origin: .zero, size: size))
            for (i, v) in values.enumerated() {
                let h = v / 50 * 300
                UIColor(red: 0.85, green: 0.47, blue: 0.34, alpha: 1).setFill()
                ctx.fill(CGRect(x: 70 + CGFloat(i) * 110, y: 340 - h, width: 70, height: h))
            }
            let attrs: [NSAttributedString.Key: Any] = [.font: UIFont.boldSystemFont(ofSize: 22), .foregroundColor: UIColor.darkGray]
            ("Retries per day" as NSString).draw(at: CGPoint(x: 70, y: 20), withAttributes: attrs)
        }
    }

    /// A one-page design note.
    private static func pdf() -> Data {
        let page = CGRect(x: 0, y: 0, width: 612, height: 792)
        return UIGraphicsPDFRenderer(bounds: page).pdfData { ctx in
            ctx.beginPage()
            let title: [NSAttributedString.Key: Any] = [.font: UIFont.boldSystemFont(ofSize: 26)]
            let body: [NSAttributedString.Key: Any] = [.font: UIFont.systemFont(ofSize: 14)]
            ("Upload retries" as NSString).draw(at: CGPoint(x: 60, y: 70), withAttributes: title)
            ("Retry up to five times, doubling the delay and never waiting more than 15 seconds. "
             + "Uploads that fail every attempt stay in the queue and are counted." as NSString)
                .draw(in: CGRect(x: 60, y: 120, width: 492, height: 200), withAttributes: body)
        }
    }
}
#endif
