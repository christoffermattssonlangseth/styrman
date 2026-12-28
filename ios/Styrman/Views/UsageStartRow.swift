import SwiftUI

struct UsageStartRow: View {
    let start: UsageStart
    let decide: (UsageStartChoice) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            Label(start.title, systemImage: start.state.pending ? "clock" : "arrow.triangle.swap")
                .font(.subheadline.weight(.semibold))
            Text(start.status).font(.caption)
            Text(start.note ?? start.reason).font(.caption).foregroundStyle(.secondary)
            if start.state.pending {
                Menu("Actions") {
                    if start.state == .asking {
                        ForEach([UsageStartChoice.wait, .substitute], id: \.self) { choice in
                            if let label = start.title(for: choice) {
                                Button(label) { decide(choice) }
                            }
                        }
                    }
                    Button("Cancel", role: .destructive) { decide(.cancel) }
                }
                .font(.caption)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// A small, session-local decision strip, shared by both conversation views.
struct LongSessionBanner: View {
    let summary: SessionSummary
    let connection: DaemonConnection
    let open: (String) -> Void
    @State private var confirm = false

    var body: some View {
        if let state = summary.longSession {
            VStack(alignment: .leading, spacing: 6) {
                if state.preparing == true {
                    ProgressView("Collecting a handoff note…")
                        .font(.footnote)
                } else if let replacement = state.replacement {
                    Text(state.replacementReady == true
                         ? "The replacement received the handoff. Your original session is still open."
                         : "Fresh session starting. The original stays open until the handoff is received.")
                        .font(.footnote)
                    Button("Open replacement") { open(replacement) }
                    if state.replacementReady == true && summary.status == .waiting {
                        Button("End original session", role: .destructive) { confirm = true }
                            .confirmationDialog("End the original session?", isPresented: $confirm, titleVisibility: .visible) {
                                Button("End original session", role: .destructive) {
                                    connection.confirmFresh(summary.id, replacement: replacement)
                                    open(replacement)
                                }
                            } message: {
                                Text("The handoff has reached the replacement. The original will be ended only if it has no new work.")
                            }
                    }
                } else if let cache = state.cache {
                    Text("Prompt held: the prompt cache may have expired.")
                        .font(.footnote)
                    let tokens = String(format: "%.1f", Double(cache.contextTokens) / 1000)
                    if let cost = cache.resumeUSD {
                        Text("Resume re-reads \(tokens)k tokens at full price (estimated $\(String(format: "%.2f", cost))).")
                            .font(.caption)
                    } else {
                        Text("Resume re-reads \(tokens)k tokens at full price.")
                            .font(.caption)
                    }
                    Button("Resume") { connection.decideCache(summary.id, offer: cache.id, fresh: false) }
                    if summary.status == .waiting {
                        Button("Start fresh with a handoff note") {
                            connection.decideCache(summary.id, offer: cache.id, fresh: true)
                        }
                    }
                    Text("Automatically resumes if unanswered after two minutes.")
                        .font(.caption2).foregroundStyle(.secondary)
                } else if let warning = state.warning, summary.status == .waiting {
                    Text(warning).font(.footnote)
                    Button("Start fresh with a handoff note") { connection.freshSession(summary.id) }
                    Button("Dismiss") { connection.dismissLongSession(summary.id) }
                }
                if let error = state.error {
                    Text(error).font(.footnote).foregroundStyle(Theme.error)
                }
            }
            .buttonStyle(.bordered)
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, Theme.Spacing.lg)
            .padding(.vertical, Theme.Spacing.sm)
            .background(.bar)
        }
    }
}

/// "Kapten answered: …" with Undo, in a helper's session while the Lead's answer
/// waits to reach the helper. Shared by both conversation views.
struct LeadAnswerRow: View {
    let session: String
    let answer: LeadAnswerShown
    let connection: DaemonConnection

    /// The row's words (tested).
    static func line(_ answer: LeadAnswerShown) -> String {
        "\(answer.leadName) answered: \(answer.answer)"
    }

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "checkmark.bubble")
                .foregroundStyle(.secondary)
            Text(Self.line(answer))
                .font(.footnote)
                .lineLimit(2)
                .frame(maxWidth: .infinity, alignment: .leading)
                .help(answer.question)
            Button("Undo") { connection.undoLeadAnswer(session, id: answer.id) }
                .font(.footnote.weight(.semibold))
                .buttonStyle(.borderless)
                .accessibilityHint("The question waits for you instead")
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(.bar)
        .accessibilityIdentifier("leadAnswerRow")
    }
}
