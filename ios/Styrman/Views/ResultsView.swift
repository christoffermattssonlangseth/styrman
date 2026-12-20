// Results: every figure, report or PDF an agent showed, kept on the Mac with what
// made it (input files, code version, command, agent, time). Browse by folder,
// look at any version, compare two images side by side, and approve a version.

import QuickLook
import SwiftUI
#if os(macOS)
import AppKit
#endif

#if !os(macOS)
/// A result and the Mac it lives on.
private struct MachineResult: Identifiable, Hashable {
    let result: ResultSummary
    let machine: String
    var id: String { "\(machine)/\(result.id)" }
}

struct ResultsView: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    /// Only this session's results (from a session's menu); nil: all.
    var session: String? = nil
    /// Results to show without asking the Mac (snapshots).
    var fixture: [ResultSummary]? = nil

    @State private var loaded: [String: [ResultSummary]] = [:]
    @State private var failures: [String: String] = [:]
    @State private var loading = true

    private var connected: [DaemonConnection] { machines.all.filter { $0.state == .connected } }

    var body: some View {
        NavigationStack {
            content
                .navigationTitle("Results")
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button("Close") { dismiss() }.keyboardShortcut(.cancelAction)
                    }
                }
                .navigationDestination(for: MachineResult.self) { item in
                    if let c = connection(item.machine) {
                        ResultDetailView(id: item.result.id, title: item.result.name).environment(c)
                    }
                }
                .task {
                    if let fixture, let c = connected.first {
                        loaded[key(c)] = fixture
                        loading = false
                    } else {
                        await load()
                    }
                }
                .refreshable { await load() }
        }
    }

    @ViewBuilder private var content: some View {
        let all = connected.flatMap { c in (loaded[key(c)] ?? []).map { MachineResult(result: $0, machine: key(c)) } }
        if loading && all.isEmpty {
            ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if all.isEmpty {
            ContentUnavailableView {
                Label("No results yet", systemImage: "photo.on.rectangle.angled")
            } description: {
                Text(failures.values.first ?? "Figures, reports and PDFs an agent shows you are kept here, with the files and code that made them.")
            }
        } else {
            List {
                ForEach(groups(all), id: \.id) { group in
                    Section {
                        ForEach(group.items) { item in
                            NavigationLink(value: item) {
                                ResultRow(result: item.result)
                                    .environment(connection(item.machine) ?? connected[0])
                            }
                        }
                    } header: {
                        Text(group.title)
                    }
                }
                ForEach(failures.sorted(by: { $0.key < $1.key }), id: \.key) { _, message in
                    Text(message).font(.footnote).foregroundStyle(.secondary)
                }
            }
            .listStyle(.insetGrouped)
        }
    }

    private struct Group: Identifiable {
        let id: String
        let title: String
        let items: [MachineResult]
    }

    /// By folder (and Mac, when there are several), newest first.
    private func groups(_ all: [MachineResult]) -> [Group] {
        let several = connected.count > 1
        var out: [Group] = []
        for machine in Set(all.map(\.machine)).sorted() {
            let mine = all.filter { $0.machine == machine }
            for g in ResultGroup.grouped(mine.map(\.result)) {
                let host = connection(machine)?.host ?? ""
                out.append(Group(id: "\(machine)/\(g.folder)",
                                 title: several && !host.isEmpty ? "\(g.name) · \(host)" : g.name,
                                 items: g.results.map { MachineResult(result: $0, machine: machine) }))
            }
        }
        return out.sorted { ($0.items.first?.result.updatedMs ?? 0) > ($1.items.first?.result.updatedMs ?? 0) }
    }

    private func key(_ c: DaemonConnection) -> String { c.credentials?.deviceId ?? c.host }
    private func connection(_ key: String) -> DaemonConnection? { connected.first { self.key($0) == key } }

    private func load() async {
        loading = true
        defer { loading = false }
        // One Mac after another: there are only a few, and each answers from SQLite.
        for c in connected {
            let k = key(c)
            do {
                loaded[k] = try await c.results(session: session)
                failures[k] = nil
            } catch {
                failures[k] = error.localizedDescription
            }
        }
    }
}

/// A result in the list: thumbnail, name, versions, who approved.
private struct ResultRow: View {
    let result: ResultSummary

    var body: some View {
        HStack(spacing: 12) {
            ResultThumbnail(id: result.id, version: result.latest)
                .frame(width: 56, height: 56)
            VStack(alignment: .leading, spacing: 3) {
                Text(result.name).font(.body.weight(.medium)).foregroundStyle(Theme.textPrimary).lineLimit(1)
                Text(result.path).font(.caption).foregroundStyle(Theme.textSecondary).lineLimit(1).truncationMode(.middle)
                HStack(spacing: 6) {
                    Text(result.versions == 1 ? "1 version" : "\(result.versions) versions")
                    Text("·")
                    Text(SessionCard.ago(result.latest.created)).monospacedDigit()
                    if let a = result.approved {
                        Label("v\(a.version) approved", systemImage: "checkmark.seal.fill")
                            .labelStyle(.titleAndIcon)
                            .foregroundStyle(Theme.live)
                    }
                }
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
            }
        }
        .padding(.vertical, 2)
        .accessibilityElement(children: .combine)
    }
}

/// A small picture of a version: the image itself, or an icon for other files.
struct ResultThumbnail: View {
    @Environment(DaemonConnection.self) private var connection
    let id: String
    let version: ResultVersion
    @State private var image: UIImage?

    var body: some View {
        // The tile sets the size and the picture fills it from an overlay: as the
        // ZStack's child a wide picture made the stack as wide as itself, and the
        // clip and frame went around that (plots spilled out past the tile).
        RoundedRectangle(cornerRadius: 10, style: .continuous).fill(Theme.codeFill)
            .overlay {
                if let image {
                    Image(uiImage: image).resizable().scaledToFill()
                } else {
                    Image(systemName: ResultFileKind.symbol(version.mime)).font(.title3).foregroundStyle(.secondary)
                }
            }
        .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(Theme.hairline))
        .task(id: "\(id)/\(version.version)") {
            guard version.isImage, image == nil else { return }
            if let data = try? await connection.resultFile(id, version: version.version) {
                image = await Task.detached { UIImage(data: data)?.preparingThumbnail(of: CGSize(width: 160, height: 160)) }.value
            }
        }
    }
}

#endif

enum ResultFileKind {
    static func symbol(_ mime: String) -> String {
        if mime == "application/pdf" { return "doc.richtext" }
        if mime.hasPrefix("image/") { return "photo" }
        if mime.hasPrefix("video/") { return "film" }
        if mime.hasPrefix("audio/") { return "waveform" }
        if mime.hasPrefix("text/") || mime.contains("json") { return "doc.text" }
        return "doc"
    }
}

/// One result: a version (newest by default), where it came from, compare, approve.
struct ResultDetailView: View {
    @Environment(DaemonConnection.self) private var connection
    let id: String
    let title: String
    /// A result to show without asking the Mac (snapshots).
    var fixture: ResultDetail? = nil

    @State private var detail: ResultDetail?
    @State private var selected: Int?
    @State private var failed: String?
    @State private var approving = false
    @State private var showProvenance = false
    @State private var comparing = false
    @State private var preview: URL?

    private var current: ResultVersion? {
        guard let detail else { return nil }
        return detail.versions.first { $0.version == selected } ?? detail.versions.first
    }

    var body: some View {
        ScrollView {
            if let detail, let v = current {
                VStack(alignment: .leading, spacing: Theme.Spacing.lg) {
                    if detail.versions.count > 1 { versionPicker(detail) }
                    ResultPreview(id: id, version: v, open: { url in preview = url })
                    approvalLine(detail, v)
                    ProvenanceSummary(version: v, folder: detail.folder)
                    Button { showProvenance = true } label: {
                        Label("Where it came from", systemImage: "info.circle")
                    }
                    .buttonStyle(.bordered)
                }
                .padding()
                .frame(maxWidth: Theme.readingWidth)
                .frame(maxWidth: .infinity)
            } else if let failed {
                ContentUnavailableView("Couldn't load it", systemImage: "exclamationmark.triangle", description: Text(failed))
            } else {
                ProgressView().padding(40)
            }
        }
        .background(Theme.canvas)
        .navigationTitle(title)
        #if !os(macOS)
        .navigationBarTitleDisplayMode(.inline)
        #endif
        .toolbar {
            if let detail, detail.versions.filter(\.isImage).count > 1 {
                ToolbarItem(placement: .primaryAction) {
                    Button { comparing = true } label: { Label("Compare", systemImage: "rectangle.split.2x1") }
                }
            }
            if let v = current {
                ToolbarItem(placement: .primaryAction) {
                    Button { Task { await approve(v) } } label: {
                        if approving { ProgressView() } else { Text("Approve") }
                    }
                    .disabled(approving)
                    .accessibilityLabel("Approve version \(v.version)")
                }
            }
        }
        .waitingSheet(isPresented: $showProvenance) {
            if let detail, let v = current {
                ProvenanceSheet(detail: detail, version: v)
                    #if os(macOS)
                    .frame(minWidth: 460, idealWidth: 560, minHeight: 420, idealHeight: 620)
                    #else
                    .macSheet(width: 560, height: 620)
                    #endif
            }
        }
        .waitingSheet(isPresented: $comparing) {
            if let detail {
                CompareView(detail: detail, left: older(than: current, in: detail), right: current?.version ?? 1)
                    .environment(connection)
                    #if os(macOS)
                    .frame(minWidth: 640, idealWidth: 980, minHeight: 420, idealHeight: 680)
                    #else
                    .macSheet(width: 980, height: 680)
                    #endif
            }
        }
        .modifier(DocumentFilePreview(file: $preview))
        .task { if let fixture { detail = fixture } else { await load() } }
        .refreshable { await load() }
    }

    private func versionPicker(_ detail: ResultDetail) -> some View {
        Picker("Version", selection: Binding(get: { current?.version ?? 0 }, set: { selected = $0 })) {
            ForEach(detail.versions) { v in
                Text(detail.approvals(of: v.version).isEmpty ? "Version \(v.version)" : "Version \(v.version) ✓")
                    .tag(v.version)
            }
        }
        .pickerStyle(.menu)
    }

    @ViewBuilder private func approvalLine(_ detail: ResultDetail, _ v: ResultVersion) -> some View {
        let approvals = detail.approvals(of: v.version)
        if approvals.isEmpty {
            Text(detail.approvals.isEmpty ? "Not approved yet." : "Version \(detail.approvals[0].version) is the approved one.")
                .font(.subheadline).foregroundStyle(Theme.textSecondary)
        } else {
            ForEach(approvals, id: \.self) { a in
                Label("Approved by \(a.by), \(Self.when(a.atMs))", systemImage: "checkmark.seal.fill")
                    .font(.subheadline).foregroundStyle(Theme.live)
            }
        }
    }

    /// The version before `v` (to compare with), or the oldest.
    private func older(than v: ResultVersion?, in detail: ResultDetail) -> Int {
        let images = detail.versions.filter(\.isImage)
        guard let v else { return images.last?.version ?? 1 }
        return images.first { $0.version < v.version }?.version ?? images.last?.version ?? 1
    }

    static func when(_ ms: Int64) -> String {
        Date(timeIntervalSince1970: TimeInterval(ms) / 1000).formatted(date: .abbreviated, time: .shortened)
    }

    private func load() async {
        do {
            detail = try await connection.result(id)
            failed = nil
        } catch {
            failed = error.localizedDescription
        }
    }

    private func approve(_ v: ResultVersion) async {
        approving = true
        defer { approving = false }
        do {
            detail = try await connection.approveResult(id, version: v.version)
            selected = v.version
        } catch {
            failed = error.localizedDescription
        }
    }
}

/// A version large: images inline, other files as a card; tap to open full screen.
private struct ResultPreview: View {
    @Environment(DaemonConnection.self) private var connection
    let id: String
    let version: ResultVersion
    let open: (URL) -> Void
    #if os(macOS)
    @State private var image: NSImage?
    #else
    @State private var image: UIImage?
    #endif
    @State private var failed: String?
    /// True while the version is fetched from the Mac before Quick Look opens.
    @State private var opening = false

    var body: some View {
        Button { Task { await openFull() } } label: {
            Group {
                if let image {
                    #if os(macOS)
                    Image(nsImage: image).resizable().scaledToFit()
                        .frame(maxWidth: .infinity, maxHeight: 460)
                    #else
                    Image(uiImage: image).resizable().scaledToFit()
                        .frame(maxWidth: .infinity, maxHeight: 460)
                    #endif
                } else if version.isImage, failed == nil {
                    ProgressView().frame(maxWidth: .infinity).frame(height: 260)
                } else {
                    HStack(spacing: 12) {
                        Image(systemName: ResultFileKind.symbol(version.mime)).font(.largeTitle).foregroundStyle(.secondary)
                        VStack(alignment: .leading) {
                            Text("Open version \(version.version)").font(.headline)
                            Text(ByteCountFormatter.string(fromByteCount: version.bytes, countStyle: .file))
                                .font(.caption).foregroundStyle(.secondary)
                        }
                        Spacer()
                    }
                    .padding()
                }
            }
            .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous).strokeBorder(Theme.hairline))
            .overlay(alignment: .center) {
                if opening {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text("Opening…").font(.footnote.weight(.medium)).lineLimit(1)
                    }
                    .padding(.horizontal, 14).padding(.vertical, 9)
                    .background(.regularMaterial, in: Capsule())
                    .transition(.opacity)
                }
            }
            .animation(.snappy, value: opening)
        }
        .buttonStyle(.plain)
        .disabled(connection.isDemo)
        .accessibilityHint(connection.isDemo ? "" : "Opens it full screen")
        .task(id: version.version) { await loadImage() }
        if let failed { Text(failed).font(.caption).foregroundStyle(.secondary) }
    }

    private func loadImage() async {
        image = nil
        guard version.isImage else { return }
        do {
            let data = try await connection.resultFile(id, version: version.version)
            #if os(macOS)
            image = NSImage(data: data)
            #else
            image = UIImage(data: data)
            #endif
        } catch { failed = error.localizedDescription }
    }

    private func openFull() async {
        guard !opening else { return }
        opening = true
        defer { opening = false }
        do {
            let data = try await connection.resultFile(id, version: version.version)
            let ext = ResultsFiles.ext(version.mime)
            let url = FileManager.default.temporaryDirectory
                .appending(path: "results-\(version.sha256.prefix(16))")
                .appendingPathExtension(ext)
            try data.write(to: url, options: .atomic)
            open(url)
        } catch { failed = error.localizedDescription }
    }
}

enum ResultsFiles {
    static func ext(_ mime: String) -> String {
        switch mime {
        case "image/png": "png"
        case "image/jpeg": "jpg"
        case "image/gif": "gif"
        case "image/webp": "webp"
        case "image/heic": "heic"
        case "image/tiff": "tiff"
        case "image/svg+xml": "svg"
        case "application/pdf": "pdf"
        case "text/csv": "csv"
        case "text/markdown": "md"
        case "text/html": "html"
        case "application/json": "json"
        case "video/mp4": "mp4"
        case "video/quicktime": "mov"
        default: "txt"
        }
    }
}

/// The few provenance lines that matter most, under the picture.
private struct ProvenanceSummary: View {
    let version: ResultVersion
    let folder: String

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let caption = version.caption { Text(caption).font(.body) }
            line("person.crop.circle", "Made by \(version.agent) on \(version.machine), \(ResultDetailView.when(version.createdMs))")
            if let code = version.code {
                line("arrow.triangle.branch", ProvenanceText.code(code))
            }
            if let command = version.command {
                line("terminal", command, mono: true)
            }
            if !version.inputs.isEmpty {
                line("doc.on.doc", version.inputs.count == 1 ? "1 input file" : "\(version.inputs.count) input files")
            }
        }
        .font(.subheadline)
        .foregroundStyle(Theme.textSecondary)
    }

    private func line(_ symbol: String, _ text: String, mono: Bool = false) -> some View {
        Label {
            Text(text).font(mono ? Theme.mono : .subheadline).lineLimit(3).textSelection(.enabled)
        } icon: {
            Image(systemName: symbol)
        }
    }
}

enum ProvenanceText {
    static func code(_ c: ResultCodeVersion) -> String {
        let branch = c.branch.map { " on \($0)" } ?? ""
        return c.dirty ? "Commit \(c.shortCommit)\(branch), with uncommitted changes" : "Commit \(c.shortCommit)\(branch)"
    }
}

/// Everything recorded about a version.
struct ProvenanceSheet: View {
    @Environment(\.dismiss) private var dismiss
    let detail: ResultDetail
    let version: ResultVersion

    var body: some View {
        NavigationStack {
            List {
                Section("File") {
                    row("Path", detail.path)
                    row("Folder", detail.folder)
                    row("Version", "\(version.version) of \(detail.versions.count)")
                    row("Size", ByteCountFormatter.string(fromByteCount: version.bytes, countStyle: .file))
                    row("Fingerprint", String(version.sha256.prefix(16)), mono: true)
                }
                Section("Made by") {
                    row("Agent", version.agent)
                    if let t = version.sessionTitle { row("Session", t) }
                    row("Session id", version.session, mono: true)
                    row("Mac", version.machine)
                    row("Shown", ResultDetailView.when(version.createdMs))
                }
                Section {
                    if let c = version.command {
                        Text(c).font(Theme.mono).textSelection(.enabled)
                    } else {
                        Text("Not known").foregroundStyle(.secondary)
                    }
                } header: {
                    Text("Command")
                } footer: {
                    if version.guessed {
                        Text("Read off the session's shell commands, not given by the agent.")
                    }
                }
                Section("Input files") {
                    if version.inputs.isEmpty {
                        Text("None recorded").foregroundStyle(.secondary)
                    }
                    ForEach(version.inputs, id: \.self) { i in
                        VStack(alignment: .leading, spacing: 2) {
                            Text(i.path).font(.body).textSelection(.enabled)
                            Text(i.sha256.map { "Fingerprint \($0.prefix(16))" } ?? "Too large to fingerprint")
                                .font(.caption.monospaced()).foregroundStyle(.secondary)
                        }
                    }
                }
                Section("Code") {
                    if let c = version.code {
                        row("Commit", c.commit, mono: true)
                        if let b = c.branch { row("Branch", b) }
                        row("Uncommitted changes", c.dirty ? "Yes" : "No")
                        if let d = c.diffSha256 { row("Changes fingerprint", String(d.prefix(16)), mono: true) }
                    } else {
                        Text("Not in a git repository").foregroundStyle(.secondary)
                    }
                }
                Section("Approvals") {
                    let mine = detail.approvals(of: version.version)
                    if mine.isEmpty { Text("Not approved").foregroundStyle(.secondary) }
                    ForEach(mine, id: \.self) { a in
                        row(a.by, ResultDetailView.when(a.atMs))
                    }
                }
            }
            .navigationTitle("Version \(version.version)")
            #if !os(macOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }.keyboardShortcut(.defaultAction)
                }
            }
        }
    }

    private func row(_ label: String, _ value: String, mono: Bool = false) -> some View {
        LabeledContent(label) {
            Text(value).font(mono ? .callout.monospaced() : .callout).textSelection(.enabled).multilineTextAlignment(.trailing)
        }
    }
}

/// Two image versions side by side (stacked on a narrow phone), each with its picker.
struct CompareView: View {
    @Environment(\.dismiss) private var dismiss
    #if !os(macOS)
    @Environment(\.horizontalSizeClass) private var sizeClass
    #endif
    let detail: ResultDetail
    @State var left: Int
    @State var right: Int

    private var images: [ResultVersion] { detail.versions.filter(\.isImage) }

    var body: some View {
        NavigationStack {
            Group {
                #if os(macOS)
                HStack(alignment: .top, spacing: Theme.Spacing.md) { side($left); side($right) }
                #else
                if sizeClass == .compact {
                    VStack(spacing: Theme.Spacing.md) { side($left); side($right) }
                } else {
                    HStack(alignment: .top, spacing: Theme.Spacing.md) { side($left); side($right) }
                }
                #endif
            }
            .padding()
            .background(Theme.canvas)
            .navigationTitle("Compare")
            #if !os(macOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }.keyboardShortcut(.defaultAction)
                }
            }
        }
    }

    private func side(_ selection: Binding<Int>) -> some View {
        let v = images.first { $0.version == selection.wrappedValue } ?? images.first
        return VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            Picker("Version", selection: selection) {
                ForEach(images) { Text("Version \($0.version)").tag($0.version) }
            }
            .pickerStyle(.menu)
            if let v {
                CompareImage(id: detail.id, version: v.version)
                Text(ResultDetailView.when(v.createdMs)).font(.caption).foregroundStyle(.secondary)
                if let code = v.code {
                    Text(ProvenanceText.code(code)).font(.caption).foregroundStyle(.secondary)
                }
                if !detail.approvals(of: v.version).isEmpty {
                    Label("Approved", systemImage: "checkmark.seal.fill").font(.caption).foregroundStyle(Theme.live)
                }
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
    }
}

private struct CompareImage: View {
    @Environment(DaemonConnection.self) private var connection
    let id: String
    let version: Int
    #if os(macOS)
    @State private var image: NSImage?
    #else
    @State private var image: UIImage?
    #endif

    var body: some View {
        ZStack {
            RoundedRectangle(cornerRadius: 12, style: .continuous).fill(Theme.codeFill)
            if let image {
                #if os(macOS)
                Image(nsImage: image).resizable().scaledToFit()
                #else
                Image(uiImage: image).resizable().scaledToFit()
                #endif
            } else { ProgressView() }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .clipShape(RoundedRectangle(cornerRadius: 12, style: .continuous))
        .task(id: version) {
            image = nil
            if let data = try? await connection.resultFile(id, version: version) {
                #if os(macOS)
                image = NSImage(data: data)
                #else
                image = UIImage(data: data)
                #endif
            }
        }
    }
}
