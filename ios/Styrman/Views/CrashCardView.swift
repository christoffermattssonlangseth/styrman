// One crash card in the Inbox: where the app crashed, which build, how often and when
// (when it crashed, not when the report came), the stack, whether the watchdog put the
// last good build back, and Fix it, which starts a small helper with the stack.

import SwiftUI

struct CrashCardView: View {
    let card: CrashCard
    let connection: DaemonConnection
    var machine: String?
    /// Open a session (the helper Fix it started).
    let open: (String) -> Void
    /// The card was marked Done.
    let onDone: () -> Void

    @State private var showsStack = false
    @State private var working = false
    @State private var error: String?
    @State private var helper: String?

    private var session: String? { helper ?? card.fixSession }

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            if !Theme.selected.isCode {
                Label(card.title, systemImage: "exclamationmark.triangle")
                    .font(.headline)
                    .foregroundStyle(Theme.textPrimary)
            }
            if let machine {
                Text(machine).font(.footnote).foregroundStyle(Theme.textSecondary)
            }
            Text(card.summary())
                .font(.subheadline.weight(.medium))
                .foregroundStyle(Theme.textPrimary)
                .accessibilityIdentifier("crash-summary")
            if let at = card.crashedAt {
                Text(when(at))
                    .font(.footnote)
                    .foregroundStyle(Theme.textSecondary)
            }
            if !card.reason.isEmpty {
                Text(card.reason)
                    .font(.footnote)
                    .foregroundStyle(Theme.textSecondary)
                    .lineLimit(3)
                    .textSelection(.enabled)
            }
            if let rolledBack = card.rolledBack {
                Label(rolledBack, systemImage: "arrow.uturn.backward")
                    .font(.footnote)
                    .foregroundStyle(Theme.textSecondary)
            }
            if !card.frames.isEmpty {
                DisclosureGroup(isExpanded: $showsStack) {
                    stack
                } label: {
                    Text("Stack").font(.footnote.weight(.medium)).foregroundStyle(Theme.textSecondary)
                }
                .accessibilityIdentifier("crash-stack")
            }
            if let error {
                Text(error).font(.footnote).foregroundStyle(Theme.error)
            }
            HStack(spacing: Theme.Spacing.md) {
                if let session {
                    Button("Open helper") { open(session) }
                        .buttonStyle(StyrmanPrimaryButtonStyle())
                } else {
                    Button(working ? "Starting…" : "Fix it") { fix() }
                        .buttonStyle(StyrmanPrimaryButtonStyle())
                        .disabled(working || connection.state != .connected)
                        .accessibilityIdentifier("crash-fix")
                }
                Button("Done") { done() }
                    .buttonStyle(StyrmanSecondaryButtonStyle(fullWidth: false))
                    .disabled(working)
            }
        }
        .styrmanCard(accentBar: Theme.error, codeTitle: card.title)
        .accessibilityIdentifier("crash-card")
        // The Mac's word wins once it changes (the helper it knew of finished).
        .onChange(of: card.fixSession) { helper = nil }
    }

    private var stack: some View {
        VStack(alignment: .leading, spacing: 2) {
            ForEach(Array(card.frames.enumerated()), id: \.offset) { _, frame in
                VStack(alignment: .leading, spacing: 0) {
                    Text(frame.symbol ?? frame.address)
                        .font(.caption.monospaced().weight(frame.own ? .semibold : .regular))
                        .foregroundStyle(frame.own ? Theme.textPrimary : Theme.textSecondary)
                    if let location = frame.location {
                        Text(location).font(.caption2.monospaced()).foregroundStyle(Theme.textSecondary)
                    } else if frame.symbol != nil {
                        Text(frame.address).font(.caption2.monospaced()).foregroundStyle(Theme.textSecondary)
                    }
                }
                .lineLimit(2)
            }
            if let why = card.unsymbolicated {
                Text(why).font(.caption).foregroundStyle(Theme.textSecondary).padding(.top, 4)
            }
        }
        .textSelection(.enabled)
        .padding(8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: 6))
    }

    private func when(_ at: Date) -> String {
        let crashed = "Crashed " + at.formatted(.relative(presentation: .named))
        guard card.arrivedLate else { return crashed }
        let arrived = Date(timeIntervalSince1970: TimeInterval(card.arrivedMs) / 1000)
        return crashed + " · report came " + arrived.formatted(.relative(presentation: .named))
    }

    private func fix() {
        working = true
        error = nil
        Task {
            do {
                helper = try await connection.fixCrash(card.key).session
            } catch {
                self.error = error.localizedDescription
            }
            working = false
        }
    }

    private func done() {
        working = true
        error = nil
        Task {
            do {
                try await connection.crashDone(card.key, seen: card.crashedMs.first)
                onDone()
            } catch {
                self.error = error.localizedDescription
            }
            working = false
        }
    }
}
