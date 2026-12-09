// The files a session produced or talked about, in one list: ones the agent showed
// (`styr show`), ones it wrote or edited, and ones its replies name. Tap one to open
// it from the Mac in Quick Look (zoom, share, Save to Files); swipe to hide one.

import QuickLook
import SwiftUI

/// A file in a session's Files list.
struct SessionFile: Identifiable, Hashable {
    enum Source: Hashable {
        /// Shown with `styr show`: a copy kept by Styrman.
        case shown(SharedFile)
        /// Written or edited by the agent.
        case changed
        /// Named in a reply.
        case mentioned
    }

    /// The path as the Mac knows it (for shown files, the copy's id).
    let path: String
    let source: Source
    /// When it last came up in the conversation (its newest event).
    let order: Int

    var id: String { path }

    var name: String {
        if case .shown(let f) = source { return f.name }
        return (path as NSString).lastPathComponent
    }

    /// The path relative to the session's folder, for the second line.
    func place(in cwd: String?) -> String? {
        guard case .shown = source else {
            let dir = (path as NSString).deletingLastPathComponent
            guard !dir.isEmpty else { return nil }
            if let cwd, dir == cwd { return nil }
            if let cwd, dir.hasPrefix(cwd + "/") { return String(dir.dropFirst(cwd.count + 1)) }
            return (dir as NSString).abbreviatingWithTildeInPath
        }
        return nil
    }

    var symbol: String {
        switch (name as NSString).pathExtension.lowercased() {
        case "pdf": "doc.richtext"
        case "png", "jpg", "jpeg", "gif", "webp", "heic", "tif", "tiff", "bmp", "svg": "photo"
        case "csv", "tsv", "xlsx", "xls", "numbers": "tablecells"
        case "pptx", "ppt", "key": "rectangle.on.rectangle"
        case "mp4", "mov": "film"
        case "mp3", "m4a", "wav": "waveform"
        case "html", "htm": "globe"
        case "json": "curlybraces"
        default: "doc.text"
        }
    }

    /// The files in `items`, newest first: each path once, as shown, changed or
    /// mentioned (the first of those that applies). Only kinds the phone can open.
    static func collect(_ items: [TimelineItem], cwd: String?) -> [SessionFile] {
        var found: [String: SessionFile] = [:]
        func rank(_ s: Source) -> Int {
            switch s { case .shown: 0; case .changed: 1; case .mentioned: 2 }
        }
        func add(_ path: String, _ source: Source, _ order: Int) {
            let key = normalized(path, cwd: cwd)
            if let old = found[key], rank(old.source) < rank(source) {
                found[key] = SessionFile(path: old.path, source: old.source, order: order)
            } else {
                found[key] = SessionFile(path: path, source: source, order: order)
            }
        }
        // Newer items first; within one reply, the order it names them in.
        for (n, item) in items.enumerated() {
            let i = n * 1000
            switch item {
            case .file(_, let f):
                add("shown:" + f.file, .shown(f), i)
            case .tool(_, let t) where t.tool.kind == .edit && t.status != .failed:
                for p in t.tool.locations ?? [] where opens(p) { add(p, .changed, i) }
            case .assistant(_, let text, _):
                for (k, p) in FileMention.paths(in: text).prefix(999).enumerated() { add(p, .mentioned, i + 999 - k) }
            default:
                break
            }
        }
        return found.values.sorted { $0.order > $1.order }
    }

    /// One key for the same file written as a full path and as a relative one.
    private static func normalized(_ path: String, cwd: String?) -> String {
        var p = path
        if p.hasPrefix("./") { p.removeFirst(2) }
        if let cwd, p.hasPrefix(cwd + "/") { p = String(p.dropFirst(cwd.count + 1)) }
        return p
    }

    /// A kind the phone can open (the same kinds replies link).
    static func opens(_ path: String) -> Bool {
        !FileMention.paths(in: " " + (path as NSString).lastPathComponent).isEmpty
    }
}

struct FilesSheet: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss
    let sessionId: String
    let cwd: String?
    /// "Ask about this" in the folder browser: a mention for the message box.
    var onAsk: ((String) -> Void)?

    @State private var preview: URL?
    @State private var opening: String?
    @State private var failed: String?
    /// Files you hid from this list (kept per session on this device).
    @State private var hidden: Set<String> = []
    @State private var showHidden = false

    private var hiddenKey: String { "files.hidden.\(sessionId)" }

    var body: some View {
        let all = SessionFile.collect(connection.timeline(for: sessionId).items, cwd: cwd)
        let files = all.filter { !hidden.contains($0.id) }
        let hiddenFiles = all.filter { hidden.contains($0.id) }
        NavigationStack {
            List {
                if let cwd {
                    Section {
                        NavigationLink {
                            FileBrowserView(start: cwd, sessionFolder: cwd, onAsk: onAsk)
                        } label: {
                            Label {
                                Text("Browse \((cwd as NSString).lastPathComponent)")
                                Text((cwd as NSString).abbreviatingWithTildeInPath)
                            } icon: { Image(systemName: "folder") }
                        }
                    }
                }
                if let failed {
                    Text(failed).font(.footnote).foregroundStyle(.secondary)
                }
                Section {
                    ForEach(files) { f in
                        Button { open(f) } label: { row(f) }
                            .buttonStyle(.plain)
                            .disabled(opening != nil)
                            .swipeActions { Button("Hide", systemImage: "eye.slash") { setHidden(f, true) }.tint(.gray) }
                            .contextMenu { Button("Hide", systemImage: "eye.slash") { setHidden(f, true) } }
                    }
                } header: {
                    if cwd != nil && !files.isEmpty { Text("From this session") }
                } footer: {
                    if cwd != nil && all.isEmpty {
                        Text("PDFs, figures and documents the agent shows, writes or names show up here too.")
                    }
                }
                if !hiddenFiles.isEmpty {
                    Section {
                        if showHidden {
                            ForEach(hiddenFiles) { f in
                                Button { open(f) } label: { row(f).opacity(0.6) }
                                    .buttonStyle(.plain)
                                    .disabled(opening != nil)
                                    .swipeActions { Button("Show", systemImage: "eye") { setHidden(f, false) }.tint(.blue) }
                                    .contextMenu { Button("Show in the list", systemImage: "eye") { setHidden(f, false) } }
                            }
                        }
                    } header: {
                        Button(showHidden ? "Hide the hidden files" : "Show \(hiddenFiles.count) hidden") {
                            withAnimation(.snappy) { showHidden.toggle() }
                        }
                        .font(.footnote)
                        .textCase(nil)
                    }
                }
            }
            .onAppear {
                hidden = Set(UserDefaults.standard.stringArray(forKey: hiddenKey) ?? [])
            }
            .overlay {
                if all.isEmpty && cwd == nil {
                    ContentUnavailableView("No files yet", systemImage: "doc",
                                           description: Text("PDFs, figures and documents the agent shows, writes or names show up here."))
                }
            }
            .navigationTitle("Files")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } }
            }
            .quickLookPreview($preview)
        }
    }

    private func setHidden(_ f: SessionFile, _ hide: Bool) {
        withAnimation(.snappy) {
            if hide { hidden.insert(f.id) } else { hidden.remove(f.id) }
        }
        UserDefaults.standard.set(Array(hidden), forKey: hiddenKey)
    }

    private func row(_ f: SessionFile) -> some View {
        HStack(spacing: 12) {
            Image(systemName: f.symbol)
                .font(.title3).foregroundStyle(.secondary)
                .frame(width: 36, height: 36)
                .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
            VStack(alignment: .leading, spacing: 2) {
                Text(f.name).font(.subheadline.weight(.medium)).foregroundStyle(Theme.textPrimary).lineLimit(1)
                Text(detail(f)).font(.caption).foregroundStyle(.secondary).lineLimit(1).truncationMode(.head)
            }
            Spacer(minLength: 0)
            if opening == f.id {
                ProgressView()
            } else {
                Image(systemName: "chevron.right").font(.caption.weight(.semibold)).foregroundStyle(.tertiary)
            }
        }
        .contentShape(Rectangle())
    }

    private func detail(_ f: SessionFile) -> String {
        let what = switch f.source {
        case .shown(let s): "Shown · " + ByteCountFormatter.string(fromByteCount: s.bytes, countStyle: .file)
        case .changed: "Written or edited"
        case .mentioned: "Mentioned"
        }
        guard let place = f.place(in: cwd) else { return what }
        return what + " · " + place
    }

    private func open(_ f: SessionFile) {
        opening = f.id
        failed = nil
        Task {
            defer { opening = nil }
            do {
                switch f.source {
                case .shown(let s):
                    let data = try await connection.sharedFile(session: sessionId, file: s.file)
                    let folder = String(s.file.filter { $0.isLetter || $0.isNumber || "_-".contains($0) }.prefix(80))
                    let dir = FileManager.default.temporaryDirectory.appending(path: "shown")
                        .appending(path: folder.isEmpty ? "file" : folder)
                    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
                    let name = (s.name as NSString).lastPathComponent
                    let url = dir.appending(path: name.isEmpty || name == ".." ? "file" : name)
                    try data.write(to: url)
                    preview = url
                case .changed, .mentioned:
                    preview = try await connection.mentionedFile(session: sessionId, path: f.path)
                }
            } catch {
                failed = "Couldn't open \(f.name): \(error.localizedDescription)"
            }
        }
    }
}
