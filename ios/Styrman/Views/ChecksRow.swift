// "Done, checked": under the reply of a turn that changed the repository, what the
// project's own checks said ("✓ Checked: 214 tests pass · 38s", "✗ Claims done,
// tests fail: 3 failing"). Tap for the output. Shared by iPhone, Mac Catalyst and
// the native Mac app.

import SwiftUI

struct ChecksRow: View {
    let brief: ChecksBrief
    let sessionId: String?
    var showGroupHint = true
    @Environment(DaemonConnection.self) private var connection: DaemonConnection?
    @Environment(\.terminalLook) private var terminal
    @Environment(\.terminalFont) private var terminalFont
    @State private var showing = false

    var body: some View {
        Button { showing = true } label: { label }
            .buttonStyle(.plain)
            .disabled(brief.isRunning || brief.byCommand != nil)
            .accessibilityLabel(brief.headline)
            .accessibilityHint(brief.isRunning || brief.byCommand != nil ? "" : "Shows the output")
            .waitingSheet(isPresented: $showing) {
                ChecksSheet(brief: brief, sessionId: sessionId)
                    .environment(connection)
            }
        if showGroupHint, let sessionId,
           let group = connection?.checkFailureGroup(session: sessionId, brief: brief) {
            Text(group.hint)
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
                .padding(.horizontal, 10)
        }
    }

    private var tint: Color {
        brief.isRunning ? Theme.textSecondary : brief.isPassed ? Theme.live : Theme.error
    }

    private var detail: String {
        var parts: [String] = []
        if let took = brief.took, !brief.isRunning { parts.append(took) }
        if brief.inferred == true { parts.append("guessed checks") }
        return parts.joined(separator: " · ")
    }

    @ViewBuilder private var label: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            if brief.isRunning {
                ProgressView().controlSize(.small)
            } else {
                Image(systemName: brief.isPassed ? "checkmark.circle.fill" : "xmark.octagon.fill")
                    .foregroundStyle(tint)
            }
            Text(brief.headline)
                .foregroundStyle(brief.isBad ? Theme.error : Theme.textPrimary)
                .fontWeight(brief.isBad ? .semibold : .regular)
            if !detail.isEmpty {
                Text("· " + detail).foregroundStyle(Theme.textSecondary)
            }
            Spacer(minLength: 0)
            if !brief.isRunning && brief.byCommand == nil {
                Image(systemName: "chevron.right").font(.caption2.weight(.semibold)).foregroundStyle(.tertiary)
            }
        }
        .font(terminal ? terminalFont : .footnote)
        .lineLimit(2)
        .padding(.horizontal, 10).padding(.vertical, 7)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(tint.opacity(brief.isRunning ? 0.06 : 0.10),
                    in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
        .contentShape(Rectangle())
    }
}

struct ChecksFailureGroupCard: View {
    let group: ChecksFailureGroup
    let connection: DaemonConnection
    let open: (String) -> Void
    @State private var showingOutput = false
    @State private var askedRun: String?
    @State private var confirmingAsk = false
    @State private var pendingAsk: ChecksFailureGroup?

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            Button { showingOutput = true } label: {
                Label(group.headline, systemImage: "xmark.octagon.fill")
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .font(.footnote.weight(.semibold))
            .foregroundStyle(Theme.error)
            .accessibilityHint("Shows the earliest check output")

            Text(group.diagnostic)
                .font(.caption.monospaced())
                .foregroundStyle(Theme.textPrimary)
                .textSelection(.enabled)

            ForEach(group.members) { member in
                Button { open(member.id) } label: {
                    HStack {
                        Text(member.label)
                        Spacer(minLength: 0)
                        Image(systemName: "chevron.right").font(.caption2.weight(.semibold))
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .font(.footnote)
                .accessibilityHint("Opens this session")
            }

            if connection.canAskAboutCheckFailure(group) {
                Button(askedRun == group.earliest.brief.run ? "Asked" : "Ask one agent to look") {
                    pendingAsk = group
                    confirmingAsk = true
                }
                .buttonStyle(StyrmanSecondaryButtonStyle())
                .disabled(askedRun == group.earliest.brief.run)
            }
        }
        .padding(Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Theme.error.opacity(0.10),
                    in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
        .confirmationDialog("Ask one agent to look?", isPresented: $confirmingAsk, presenting: pendingAsk) { pending in
            Button("Send prompt") {
                guard connection.canAskAboutCheckFailure(pending) else { return }
                if connection.sendPrompt(session: pending.earliest.id, text: pending.prompt) {
                    askedRun = pending.earliest.brief.run
                }
            }
        } message: { pending in
            Text("Ask \(pending.earliest.label) to investigate in its own branch.")
        }
        .waitingSheet(isPresented: $showingOutput) {
            ChecksSheet(brief: group.earliest.brief, sessionId: group.earliest.id)
                .environment(connection)
        }
    }
}

/// A run's commands and the end of their output, monospaced.
struct ChecksSheet: View {
    let brief: ChecksBrief
    let sessionId: String?
    @Environment(DaemonConnection.self) private var connection: DaemonConnection?
    @Environment(\.dismiss) private var dismiss
    @State private var run: ChecksRun?
    @State private var failed: String?
    @State private var rerun: String?

    var body: some View {
        NavigationStack {
            ScrollViewReader { proxy in
                ScrollView {
                    VStack(alignment: .leading, spacing: 12) {
                        header
                        if let run {
                            output(run)
                        } else if let failed {
                            Text(failed).font(.footnote).foregroundStyle(Theme.textSecondary)
                        } else if sessionId != nil, connection != nil {
                            ProgressView().frame(maxWidth: .infinity).padding(.top, 40)
                        }
                        Color.clear.frame(height: 1).id("end")
                    }
                    .padding(16)
                    .frame(maxWidth: Theme.readingWidth, alignment: .leading)
                    .frame(maxWidth: .infinity)
                }
                .background(Theme.canvas)
                .onChange(of: run?.output) { _, _ in
                    // The failures are at the end.
                    proxy.scrollTo("end", anchor: .bottom)
                }
            }
            .navigationTitle("Checks")
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
                if let sessionId, connection != nil, !brief.isRehearsal, run?.rehearsal == nil {
                    ToolbarItem(placement: .primaryAction) {
                        Button("Run again") { runAgain(sessionId: sessionId) }
                            .disabled(rerun == "started")
                    }
                }
            }
        }
        .task { await load() }
        #if os(macOS)
        .frame(minWidth: 560, minHeight: 480)
        #endif
    }

    private var header: some View {
        VStack(alignment: .leading, spacing: 4) {
            Label(brief.headline, systemImage: brief.isPassed ? "checkmark.circle.fill" : "xmark.octagon.fill")
                .font(.headline)
                .foregroundStyle(brief.isPassed ? Theme.live : Theme.error)
            Text(subtitle).font(.footnote).foregroundStyle(Theme.textSecondary)
            if let rerun {
                Text(rerun == "started" ? "Running again; the result shows in the conversation." : rerun)
                    .font(.footnote).foregroundStyle(Theme.textSecondary)
            }
        }
    }

    private var subtitle: String {
        var parts: [String] = []
        if let took = brief.took { parts.append("took \(took)") }
        let started = Date(timeIntervalSince1970: Double(brief.startedMs) / 1000)
        parts.append(started.formatted(.relative(presentation: .named)))
        if brief.inferred == true {
            parts.append("checks guessed from the project; add .styrman/checks.toml to choose")
        }
        return parts.joined(separator: " · ")
    }

    @ViewBuilder private func output(_ run: ChecksRun) -> some View {
        if !run.commands.isEmpty {
            VStack(alignment: .leading, spacing: 2) {
                ForEach(run.commands, id: \.self) { c in
                    Text("\(c.name): \(c.run)").font(.caption.monospaced()).foregroundStyle(Theme.textSecondary)
                }
            }
        }
        VStack(alignment: .leading, spacing: 6) {
            if run.truncated {
                Text("… earlier lines left out").font(.caption).foregroundStyle(Theme.textSecondary)
            }
            Text(run.output.isEmpty ? "(no output)" : run.output)
                .font(.system(.caption, design: .monospaced))
                .foregroundStyle(Theme.textPrimary)
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(12)
        .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
        if let freshness = run.freshness {
            Text(freshness.label).font(.footnote).foregroundStyle(Theme.textSecondary)
        }
    }

    private func load() async {
        guard let sessionId, let connection else { return }
        do {
            run = try await connection.checksRun(session: sessionId, run: brief.run)
        } catch {
            failed = error.localizedDescription
        }
    }

    private func runAgain(sessionId: String) {
        guard let connection else { return }
        rerun = "started"
        Task {
            do {
                try await connection.rerunChecks(session: sessionId)
            } catch {
                rerun = error.localizedDescription
            }
        }
    }
}
