import SwiftUI
#if os(macOS)
import AppKit
#endif

/// Morning brief: one card a day of what every agent did since you last looked,
/// what waits for you and what broke; each row opens what it's about. Not the
/// crew's goal brief (`BriefView`).
struct MorningBriefView: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    @Environment(\.openURL) private var openURL
    /// Open a session (its approval or question shows there).
    var open: (String, DaemonConnection) -> Void = { _, _ in }
    /// Open a card deck.
    var openDeck: (String, String, DaemonConnection) -> Void = { _, _, _ in }
    /// Open a task for people.
    var openTask: (TaskSummary, DaemonConnection) -> Void = { _, _ in }
    /// Fixed briefs for previews and snapshots (no request, no "seen").
    var fixture: [(brief: MorningBrief, connection: DaemonConnection)]? = nil

    private var briefs: [(brief: MorningBrief, connection: DaemonConnection)] {
        fixture ?? machines.morningBriefs
    }

    private var several: Bool { briefs.count > 1 }

    var body: some View {
        let showMailbox = Set(briefs.flatMap { $0.brief.mail.map(\.account) }).count > 1
        List {
            if briefs.isEmpty {
                ContentUnavailableView(
                    machines.all.contains(where: { $0.state == .connected }) ? "Loading the brief" : "Not connected",
                    systemImage: "sun.horizon",
                    description: Text("What your agents did since you last looked, what waits for you and what broke.")
                )
                .listRowBackground(Color.clear)
            }
            ForEach(Array(briefs.enumerated()), id: \.offset) { _, entry in
                content(entry.brief, on: entry.connection, showMailbox: showMailbox)
            }
        }
        .navigationTitle("Morning brief")
        #if !os(macOS)
        .navigationBarTitleDisplayMode(.inline)
        #endif
        .toolbar {
            ToolbarItem(placement: .cancellationAction) {
                Button("Done") { dismiss() }
                    .keyboardShortcut(.cancelAction)
            }
        }
        .onAppear { if fixture == nil { machines.requestMorningBriefs() } }
        // Read once it's been shown: the next brief starts from here.
        .onDisappear { if fixture == nil { machines.markBriefsSeen() } }
    }

    private func nightLabel(_ n: MorningBrief.Night) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Label(n.headline, systemImage: n.kind == "explore" ? "moon.stars" : "checkmark.seal")
                .foregroundStyle(Theme.textPrimary)
            Text(n.kind == "explore" ? "Exploratory notebook" : "Confirm report")
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
        }
    }

    @ViewBuilder
    private func content(_ brief: MorningBrief, on c: DaemonConnection, showMailbox: Bool) -> some View {
        Section {
            VStack(alignment: .leading, spacing: 4) {
                if brief.jobsHeadline != nil {
                    NavigationLink {
                        List(brief.jobs) { run in
                            NavigationLink {
                                JobRunView(connection: c, runId: run.id, initialRun: run, openSession: open)
                            } label: {
                                JobRunRow(run: run)
                            }
                        }
                        .scrollContentBackground(.hidden)
                        .background(Theme.canvas)
                        .navigationTitle("Job runs")
                    } label: {
                        Text(brief.headline).font(.headline).foregroundStyle(Theme.textPrimary)
                    }
                } else {
                    Text(brief.headline).font(.headline).foregroundStyle(Theme.textPrimary)
                }
                Text(several ? "\(c.host), \(MorningBrief.span(ms: brief.untilMs - brief.sinceMs))"
                             : MorningBrief.span(ms: brief.untilMs - brief.sinceMs).capitalizedFirst)
                    .font(.subheadline)
                    .foregroundStyle(Theme.textSecondary)
            }
            .padding(.vertical, 2)
        }
        if !brief.shift.isEmpty {
            Section("Night shift") {
                ForEach(brief.shift) { ShiftGoalRow(goal: $0) }
            }
        }
        if !brief.nights.isEmpty {
            Section("Nights") {
                ForEach(brief.nights) { n in
                    NavigationLink {
                        NightDetailView(id: n.id, title: n.title)
                            .environment(c)
                    } label: {
                        nightLabel(n)
                    }
                }
            }
        }
        if !brief.waiting.isEmpty {
            Section("Waiting for you") {
                ForEach(brief.waiting) { w in
                    row(symbol: w.symbol, tint: Theme.attention, title: w.title, detail: w.detail,
                        trailing: ago(w.sinceMs, now: brief.untilMs)) {
                        if let deck = w.deck {
                            openDeck(deck, w.title, c)
                        } else if let s = w.session {
                            open(s, c)
                        }
                    }
                }
            }
        }
        if !brief.mail.isEmpty {
            Section("Mail") {
                ForEach(Array(brief.mail.enumerated()), id: \.offset) { _, message in
                    mailRow(message, showMailbox: showMailbox, now: brief.untilMs)
                }
            }
        }
        if !brief.tasks.isEmpty {
            Section("Tasks for you") {
                ForEach(brief.tasks) { t in
                    let nowMs = Int64(Date().timeIntervalSince1970 * 1000)
                    let overdue = t.isOverdue(nowMs: nowMs)
                    row(symbol: t.kind.symbol, tint: overdue ? Theme.error : Theme.accent, title: t.title,
                        detail: t.detailLine,
                        trailing: t.dueMs.map { TaskDue.text(dueMs: $0, nowMs: nowMs) }) {
                        openTask(t, c)
                    }
                }
            }
        }
        if !brief.broke.isEmpty {
            Section("Broke") {
                ForEach(brief.broke) { b in
                    row(symbol: b.symbol, tint: Theme.error, title: b.title, detail: b.detail,
                        trailing: b.atMs > 0 ? ago(b.atMs, now: brief.untilMs) : nil,
                        action: b.session.map { s in { open(s, c) } })
                }
            }
        }
        if !brief.worked.isEmpty {
            Section("Worked") {
                ForEach(brief.worked) { w in
                    workRow(w) { open(w.session, c) }
                }
            }
        }
    }

    private func row(symbol: String, tint: Color, title: String, detail: String?, trailing: String?,
                     action: (() -> Void)?) -> some View {
        Button { action?() } label: {
            HStack(alignment: .firstTextBaseline, spacing: 10) {
                Image(systemName: symbol)
                    .foregroundStyle(tint)
                    .frame(width: 22)
                VStack(alignment: .leading, spacing: 2) {
                    Text(title)
                        .font(.body)
                        .foregroundStyle(Theme.textPrimary)
                        .lineLimit(1)
                    if let detail {
                        Text(detail)
                            .font(.subheadline)
                            .foregroundStyle(Theme.textSecondary)
                            .lineLimit(2)
                    }
                }
                Spacer(minLength: 4)
                if let trailing {
                    Text(trailing)
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(action == nil)
    }

    private func mailRow(_ message: MailNeed, showMailbox: Bool, now: Int64) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            Image(systemName: "envelope")
                .foregroundStyle(Theme.attention)
                .frame(width: 22)
            VStack(alignment: .leading, spacing: 2) {
                Text(verbatim: message.sender)
                    .font(.body)
                    .foregroundStyle(Theme.textPrimary)
                    .lineLimit(1)
                Text(verbatim: message.subject)
                    .font(.subheadline)
                    .foregroundStyle(Theme.textSecondary)
                    .lineLimit(1)
                if showMailbox {
                    Text(verbatim: message.mailbox)
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)
                        .lineLimit(1)
                }
            }
            Spacer(minLength: 4)
            Text(ago(message.receivedMs, now: now))
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
        }
        .contentShape(Rectangle())
        .contextMenu {
            Button("Copy sender") { copyMailText(message.fromAddress) }
            Button("Copy subject") { copyMailText(message.subject) }
            if let url = message.gmailURL {
                Button("Open in Gmail") { openURL(url) }
            }
        }
    }

    private func copyMailText(_ text: String) {
        #if os(macOS)
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        #else
        UIPasteboard.general.string = text
        #endif
    }

    private func workRow(_ w: MorningBrief.Work, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    Circle()
                        .fill(w.running ? Theme.live : Theme.textSecondary.opacity(0.5))
                        .frame(width: 7, height: 7)
                    Text([w.folder, w.title].compactMap { $0 }.joined(separator: " · "))
                        .font(.body)
                        .foregroundStyle(Theme.textPrimary)
                        .lineLimit(1)
                }
                if let outcome = w.outcome {
                    Text(outcome)
                        .font(.subheadline)
                        .foregroundStyle(Theme.textSecondary)
                        .lineLimit(2)
                }
                Text("\(AgentKind(rawValue: w.agent)?.displayName ?? "Agent") · \(w.summary)")
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    private func ago(_ ms: Int64, now: Int64) -> String {
        let minutes = max(0, Int((now - ms) / 60_000))
        if minutes < 60 { return "\(minutes)m" }
        if minutes < 48 * 60 { return "\(minutes / 60)h" }
        return "\(minutes / (24 * 60))d"
    }
}

private extension String {
    var capitalizedFirst: String { prefix(1).uppercased() + dropFirst() }
}

private struct ShiftGoalRow: View {
    let goal: MorningBrief.ShiftGoal

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Label(goal.goal, systemImage: goal.symbol)
                .foregroundStyle(Theme.textPrimary)
            Text(goal.report ?? goal.state.capitalizedFirst)
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
        }
    }
}
