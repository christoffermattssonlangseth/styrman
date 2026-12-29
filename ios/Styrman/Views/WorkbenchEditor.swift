import SwiftUI

struct WorkbenchDiffView: View {
    let file: FileDiff
    let openFile: () -> Void

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                Image(systemName: "doc.text")
                Text(file.path).font(.system(size: Theme.fixed(12), design: .monospaced)).lineLimit(1)
                DiffCounts(diffs: [file])
                Spacer()
                Button("Open File", action: openFile).buttonStyle(.borderless)
            }.padding(12)
            Divider()
            GeometryReader { geo in
                ScrollView([.horizontal, .vertical]) {
                    if geo.size.width > 620 {
                        VStack(spacing: 0) {
                            HStack(spacing: 0) {
                                Text("BEFORE").frame(maxWidth: .infinity, alignment: .leading)
                                Text("AFTER").frame(maxWidth: .infinity, alignment: .leading)
                            }.font(.system(size: Theme.fixed(10), weight: .semibold)).foregroundStyle(Theme.textSecondary)
                                .padding(8).background(Theme.surface)
                            LazyVStack(spacing: 0) {
                                ForEach(Array(paired.enumerated()), id: \.offset) { _, pair in
                                    HStack(spacing: 0) {
                                        line(pair.0, old: true).frame(width: geo.size.width / 2)
                                        Divider()
                                        line(pair.1, old: false).frame(width: geo.size.width / 2)
                                    }
                                }
                            }
                        }.frame(minWidth: geo.size.width)
                    } else {
                        LazyVStack(spacing: 0) {
                            ForEach(Array(file.lines.enumerated()), id: \.offset) { _, l in
                                line(l, old: l.kind == .removed)
                            }
                        }.frame(minWidth: geo.size.width)
                    }
                }.textSelection(.enabled)
            }
        }.background(Theme.canvas)
    }

    /// Align shared context and pair adjacent replacement runs.
    private var paired: [(FileDiff.Line?, FileDiff.Line?)] {
        var rows: [(FileDiff.Line?, FileDiff.Line?)] = []
        var old: [FileDiff.Line] = [], new: [FileDiff.Line] = []
        func flush() {
            for i in 0..<max(old.count, new.count) {
                rows.append((i < old.count ? old[i] : nil, i < new.count ? new[i] : nil))
            }
            old.removeAll(); new.removeAll()
        }
        for l in file.lines {
            switch l.kind {
            case .removed: old.append(l)
            case .added: new.append(l)
            case .context, .gap: flush(); rows.append((l, l))
            }
        }
        flush()
        return rows
    }

    private func line(_ line: FileDiff.Line?, old: Bool) -> some View {
        let kind = line?.kind
        let number = old ? line?.old : line?.new
        let tint = kind == .added ? Theme.diffAdded : kind == .removed ? Theme.diffRemoved : Theme.textSecondary
        return HStack(alignment: .top, spacing: 6) {
            Text(number.map(String.init) ?? "").foregroundStyle(Theme.textSecondary).frame(width: 35, alignment: .trailing)
            Text(kind == .added ? "+" : kind == .removed ? "−" : " ").foregroundStyle(tint)
            Text(kind == .gap ? "⋯" : line?.text ?? " ").fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
        }.font(.system(size: Theme.fixed(11), design: .monospaced)).padding(.vertical, 2).frame(minHeight: 19)
            .padding(.horizontal, 4).frame(maxWidth: .infinity, alignment: .leading)
            .background(kind == .added || kind == .removed ? tint.opacity(0.12) : .clear)
    }
}

struct WorkbenchPanelContent: View {
    @Environment(DaemonConnection.self) private var connection
    let session: SessionSummary
    let mode: String
    var sampleOutput: String?
    let openFile: (String) -> Void
    @State private var run: ChecksRun?
    @State private var failure: String?
    @State private var problems: [WorkbenchProblem] = []

    var body: some View {
        Group {
            if mode == "Terminal" {
                terminal
            } else if mode == "Problems" {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 4) {
                        ForEach(problems) { problem in
                            Button {
                                if let path = problem.file { openFile(path) }
                            } label: {
                                HStack(alignment: .top, spacing: 8) {
                                    Image(systemName: "xmark.circle.fill").foregroundStyle(Theme.error)
                                    VStack(alignment: .leading, spacing: 3) {
                                        Text(problem.message).lineLimit(2)
                                        if let file = problem.file {
                                            Text(file + ":" + String(problem.line ?? 0)).foregroundStyle(Theme.textSecondary)
                                        }
                                    }
                                    Spacer()
                                }.padding(.horizontal, 12).padding(.vertical, 3)
                            }.buttonStyle(.plain).disabled(problem.file == nil)
                        }
                        if problems.isEmpty { Text(failure ?? "No parsed problems").foregroundStyle(Theme.textSecondary).padding(12) }
                    }
                }
            } else {
                ScrollView {
                    VStack(alignment: .leading, spacing: 6) {
                        if let checks = session.checks {
                            Text(checks.headline).foregroundStyle(checks.isBad ? Theme.error : Theme.live).fontWeight(.semibold)
                        }
                        Text(sampleOutput ?? run?.output ?? failure ?? (session.checks == nil ? "No checks reported for this session." : "Waiting for check output…"))
                            .textSelection(.enabled)
                        if run?.truncated == true { Text("Output truncated by Mac").foregroundStyle(Theme.attention) }
                    }.padding(12).frame(maxWidth: .infinity, alignment: .leading)
                }
            }
        }.font(.system(size: Theme.fixed(11), design: .monospaced))
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .task(id: session.checks) {
                run = nil; failure = nil; problems = []
                if let sampleOutput { problems = WorkbenchProblem.parse(sampleOutput); return }
                guard let brief = session.checks, !brief.isRunning else { return }
                do {
                    let loaded = try await connection.checksRun(session: session.id, run: brief.run)
                    guard !Task.isCancelled else { return }
                    run = loaded
                    problems = WorkbenchProblem.parse(loaded.output)
                } catch {
                    if !Task.isCancelled { failure = error.localizedDescription }
                }
            }
    }

    @ViewBuilder private var terminal: some View {
        if session.hasLiveControls {
            Group {
                if connection.liveTerminals.contains(session.id) {
                    LiveTerminal(sessionId: session.id, fontSize: 11)
                } else if let screen = connection.screens[session.id] {
                    ScrollView([.vertical, .horizontal]) { Text(screen.text).padding(10).textSelection(.enabled) }
                } else {
                    Text("Waiting for live terminal…").foregroundStyle(Theme.textSecondary)
                }
            }.task {
                while !Task.isCancelled {
                    connection.watchScreen(session.id)
                    try? await Task.sleep(for: .seconds(8))
                }
            }
        } else {
            Text("This session has no live terminal.").foregroundStyle(Theme.textSecondary)
        }
    }
}
