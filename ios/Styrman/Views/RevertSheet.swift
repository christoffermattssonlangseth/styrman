// Per-turn checkpoint revert preview, honesty warning, confirmation, and undo-revert.

import SwiftUI

struct CheckpointInfo: Decodable, Identifiable, Hashable, Sendable {
    let seq: UInt64
    let atMs: Int64
    let label: String
    let beforeRevert: Bool
    let files: [String]
    let tooBig: String?

    var id: UInt64 { seq }

    private enum CodingKeys: String, CodingKey {
        case seq, atMs = "at_ms", label, beforeRevert = "before_revert", files, tooBig = "too_big"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        seq = try c.decode(UInt64.self, forKey: .seq)
        atMs = try c.decode(Int64.self, forKey: .atMs)
        label = try c.decode(String.self, forKey: .label)
        beforeRevert = (try? c.decodeIfPresent(Bool.self, forKey: .beforeRevert)) ?? false
        files = (try? c.decodeIfPresent([String].self, forKey: .files)) ?? []
        tooBig = try c.decodeIfPresent(String.self, forKey: .tooBig)
    }
}

struct RevertPreviewInfo: Decodable, Hashable, Sendable {
    let session: String
    let seq: UInt64
    let label: String
    let atMs: Int64
    let diff: String
    let truncated: Bool
    let laterTurns: [String]
    let otherSessions: [String]

    private enum CodingKeys: String, CodingKey {
        case session, seq, label, atMs = "at_ms", diff, truncated
        case laterTurns = "later_turns"
        case otherSessions = "other_sessions"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        session = try c.decode(String.self, forKey: .session)
        seq = try c.decode(UInt64.self, forKey: .seq)
        label = try c.decode(String.self, forKey: .label)
        atMs = try c.decode(Int64.self, forKey: .atMs)
        diff = try c.decode(String.self, forKey: .diff)
        truncated = (try? c.decodeIfPresent(Bool.self, forKey: .truncated)) ?? false
        laterTurns = (try? c.decodeIfPresent([String].self, forKey: .laterTurns)) ?? []
        otherSessions = (try? c.decodeIfPresent([String].self, forKey: .otherSessions)) ?? []
    }
}

/// Pure honesty warning builder for reverting a turn.
enum RevertWarning {
    static func message(laterTurns: [String], otherSessions: [String]) -> String {
        var parts: [String] = [
            "Reverting restores the entire folder to how it looked before this turn."
        ]
        if !laterTurns.isEmpty {
            let n = laterTurns.count
            let shown = laterTurns.prefix(3).joined(separator: ", ")
            let suffix = n > 3 ? " and \(n - 3) more" : ""
            parts.append("This also undoes \(n) later \(n == 1 ? "turn" : "turns") in this session (\(shown)\(suffix)).")
        }
        if !otherSessions.isEmpty {
            let n = otherSessions.count
            let shown = otherSessions.prefix(3).joined(separator: ", ")
            let suffix = n > 3 ? " and \(n - 3) more" : ""
            parts.append("\(n == 1 ? "Another session" : "\(n) other sessions") in this folder changed files since then (\(shown)\(suffix)); those edits will also be undone.")
        }
        parts.append("Any manual edits made in this folder since then will be undone too. A backup checkpoint is saved first so you can undo the revert.")
        return parts.joined(separator: " ")
    }
}

#if !os(macOS)
struct RevertPreviewSheet: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss
    let sessionId: String
    let agent: AgentKind
    let seq: UInt64
    let title: String
    var reviewChanges = false

    @State private var confirmed = false

    private var preview: RevertPreviewInfo? {
        guard let p = connection.revertPreview[sessionId], p.seq == seq else { return nil }
        return p
    }

    private var isReverting: Bool {
        connection.reverting.contains(sessionId)
    }

    private var completedUndoSeq: UInt64? {
        guard confirmed, let last = connection.lastRevertUndo[sessionId], last.revertedTo == seq else {
            return nil
        }
        return last.undoSeq
    }

    var body: some View {
        NavigationStack {
            Group {
                if let undoSeq = completedUndoSeq {
                    VStack(spacing: Theme.Spacing.md) {
                        Image(systemName: "arrow.uturn.backward.circle.fill")
                            .font(.largeTitle)
                            .foregroundStyle(Theme.color(for: agent))
                        Text("Folder reverted")
                            .font(.headline)
                        Text("Restored to before “\(title.isEmpty ? "turn #\(seq)" : title)”.")
                            .font(.subheadline)
                            .foregroundStyle(Theme.textSecondary)
                            .multilineTextAlignment(.center)
                        Button("Undo revert") {
                            confirmed = false
                            connection.revertTurn(sessionId, seq: undoSeq, review: reviewChanges)
                            dismiss()
                        }
                        .buttonStyle(StyrmanPrimaryButtonStyle(fullWidth: true))
                        Button("Done") { dismiss() }
                            .buttonStyle(StyrmanSecondaryButtonStyle(fullWidth: true))
                    }
                    .padding(Theme.Spacing.lg)
                    .styrmanCard()
                    .padding(Theme.Spacing.lg)
                    .frame(maxWidth: 460)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .background(Theme.canvas)
                } else if let preview {
                    let files = GitChanges.files(preview.diff)
                    ScrollView {
                        VStack(alignment: .leading, spacing: 14) {
                            warningBanner(preview)
                            if files.isEmpty {
                                ContentUnavailableView(
                                    "Nothing to revert",
                                    systemImage: "checkmark.circle",
                                    description: Text("The folder already matches this checkpoint.")
                                )
                            } else {
                                Text("\(files.count) \(files.count == 1 ? "file" : "files") will change")
                                    .font(.caption.weight(.semibold))
                                    .foregroundStyle(.secondary)
                                    .textCase(.uppercase)
                                DiffPreview(diffs: files, maxLines: 120)
                                if preview.truncated {
                                    Text("Long diff: only the first part is shown.")
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                }
                            }
                        }
                        .padding(Theme.Spacing.lg)
                        .frame(maxWidth: 720)
                        .frame(maxWidth: .infinity)
                    }
                    .background(Theme.canvas)
                    .safeAreaInset(edge: .bottom) {
                        if !files.isEmpty {
                            VStack(spacing: 0) {
                                Divider().overlay(Theme.hairline)
                                if isReverting {
                                    ProgressView("Reverting…")
                                        .frame(maxWidth: .infinity)
                                        .padding(.vertical, 14)
                                } else {
                                    Button(role: .destructive) {
                                        confirmed = true
                                        connection.revertTurn(sessionId, seq: seq, review: reviewChanges)
                                    } label: {
                                        Text("Confirm revert")
                                    }
                                    .buttonStyle(StyrmanDestructiveButtonStyle(fullWidth: true, filled: true))
                                    .frame(maxWidth: 560)
                                    .padding(.horizontal, Theme.Spacing.lg)
                                    .padding(.vertical, Theme.Spacing.md)
                                }
                            }
                            .frame(maxWidth: .infinity)
                            .background(Theme.canvas)
                        }
                    }
                } else {
                    ProgressView("Preparing revert preview…")
                }
            }
            .navigationTitle("Revert turn")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
            }
        }
        .onAppear {
            connection.previewRevert(sessionId, seq: seq)
        }
    }

    private func warningBanner(_ preview: RevertPreviewInfo) -> some View {
        let hasExtra = !preview.laterTurns.isEmpty || !preview.otherSessions.isEmpty
        return HStack(alignment: .top, spacing: 10) {
            Image(systemName: hasExtra ? "exclamationmark.triangle.fill" : "info.circle.fill")
                .foregroundStyle(hasExtra ? Theme.attention : Theme.textSecondary)
                .padding(.top, 2)
            Text(RevertWarning.message(laterTurns: preview.laterTurns, otherSessions: preview.otherSessions))
                .font(.footnote)
                .foregroundStyle(Theme.textPrimary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard(accentBar: hasExtra ? Theme.attention : nil)
    }
}
#endif
