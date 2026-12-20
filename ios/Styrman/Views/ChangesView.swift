// The session folder's uncommitted changes, file by file, with comments on lines
// that go back to the agent as one message (like reviewing a pull request).

import SwiftUI

struct ChangesSheet: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss
    let sessionId: String
    let agent: AgentKind
    let cwd: String?
    /// The review being written: kept on the device until sent.
    @State private var review = ReviewDraft()
    @State private var reviewFilter = ChangesReviewFilter()
    @State private var loaded = false
    @State private var showCommit = false
    @State private var showSendReview = false
    @State private var sentReview = false
    @State private var editing: ReviewEditTarget?
    @State private var revertTarget: CheckpointInfo?

    private var checkpoints: [CheckpointInfo] {
        guard connection.checkpointsSupported else { return [] }
        return connection.checkpoints[sessionId] ?? []
    }

    var body: some View {
        NavigationStack {
            Group {
                if connection.branchResults[sessionId]?.branch.review != nil {
                    ContentUnavailableView("Branch reviewed", systemImage: "checkmark.circle")
                } else if let c = connection.changes[sessionId] {
                    let since = c.review?.since
                    let shown = reviewFilter.isActive(hasBookmark: since != nil) ? since : nil
                    let files = shown?.files ?? c.files
                    let truncated = shown?.truncated ?? c.truncated
                    let empty = files.isEmpty && checkpoints.isEmpty && connection.lastRevertUndo[sessionId]?.undoSeq == nil
                    if empty && since == nil && c.review?.checksStale != true && c.review?.error == nil {
                        noChanges
                    } else {
                        List {
                            if let review = c.review {
                                reviewStatus(review)
                            }
                            if let undoSeq = connection.lastRevertUndo[sessionId]?.undoSeq, connection.checkpointsSupported {
                                Section {
                                    HStack {
                                        Label("Folder reverted", systemImage: "arrow.uturn.backward.circle")
                                            .font(.subheadline)
                                        Spacer()
                                        Button("Undo revert") {
                                            connection.revertTurn(sessionId, seq: undoSeq, review: true)
                                        }
                                        .font(.subheadline.weight(.semibold))
                                        .buttonStyle(.bordered)
                                    }
                                }
                            }
                            if files.isEmpty && shown != nil {
                                Section {
                                    if let done = connection.commitResult[sessionId] {
                                        Label(done, systemImage: "checkmark.circle").textCase(nil)
                                    }
                                    Text("No changes since your last review.").foregroundStyle(.secondary)
                                }
                            } else if empty {
                                noChanges
                            } else if !files.isEmpty {
                                Section {
                                    ForEach(files, id: \.path) { f in
                                        NavigationLink {
                                            FileReviewView(file: f, agent: agent, review: $review)
                                        } label: {
                                            HStack {
                                                Image(systemName: f.isNew ? "doc.badge.plus" : f.isDeleted ? "trash" : "doc.text")
                                                    .foregroundStyle(.secondary)
                                                VStack(alignment: .leading, spacing: 1) {
                                                    Text((f.path as NSString).lastPathComponent).font(.body.weight(.medium))
                                                    let dir = (f.path as NSString).deletingLastPathComponent
                                                    if !dir.isEmpty { Text(dir).font(.caption).foregroundStyle(.secondary) }
                                                }
                                                Spacer()
                                                let n = review.comments.filter { $0.path == f.path }.count
                                                if n > 0 {
                                                    Label("\(n)", systemImage: "text.bubble").font(.caption).foregroundStyle(Theme.color(for: agent))
                                                        .accessibilityLabel("\(n) comment\(n == 1 ? "" : "s")")
                                                }
                                                DiffCounts(diffs: [f])
                                            }
                                        }
                                    }
                                } header: {
                                    VStack(alignment: .leading, spacing: 4) {
                                        if let done = connection.commitResult[sessionId] {
                                            Label(done, systemImage: "checkmark.circle").textCase(nil)
                                        }
                                        Text("\(files.count) changed file\(files.count == 1 ? "" : "s")" + (c.branch.map { " on \($0)" } ?? ""))
                                    }
                                } footer: {
                                    if truncated { Text("Long diff: only the first part is shown.") }
                                    else { Text("Tap a line in a file to comment on it; long-press (or right-click) for several lines. Comments go to the agent together, as one review.") }
                                }
                            }
                            if !review.comments.isEmpty {
                                pendingReview(files: c.files + (since?.files ?? []))
                            }
                            if !checkpoints.isEmpty {
                                Section("Recent turns") {
                                    ForEach(checkpoints.prefix(12)) { cp in
                                        HStack(spacing: 10) {
                                            VStack(alignment: .leading, spacing: 2) {
                                                Text(cp.label.isEmpty ? "Turn #\(cp.seq)" : cp.label)
                                                    .font(.subheadline.weight(.medium))
                                                    .lineLimit(1)
                                                if let reason = cp.tooBig {
                                                    Text("No undo: \(reason)")
                                                        .font(.caption)
                                                        .foregroundStyle(.secondary)
                                                        .lineLimit(1)
                                                } else {
                                                    let count = cp.files.count
                                                    Text("\(count) \(count == 1 ? "file" : "files") changed · \(Date(timeIntervalSince1970: Double(cp.atMs) / 1000), format: .relative(presentation: .named))")
                                                        .font(.caption)
                                                        .foregroundStyle(.secondary)
                                                        .lineLimit(1)
                                                }
                                            }
                                            Spacer(minLength: 8)
                                            if cp.tooBig == nil {
                                                Button {
                                                    revertTarget = cp
                                                } label: {
                                                    Text("Revert")
                                                        .font(.caption.weight(.semibold))
                                                        .foregroundStyle(Theme.textPrimary)
                                                        .padding(.horizontal, 10).padding(.vertical, 6)
                                                        .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                                                }
                                                .buttonStyle(.plain)
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        .scrollContentBackground(.hidden)
                        .background(Theme.canvas)
                    }
                } else {
                    ProgressView("Reading changes…")
                }
            }
            .background(Theme.canvas)
            .navigationTitle("Changes")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
                ToolbarItem(placement: .primaryAction) {
                    Button {
                        connection.getChanges(sessionId, review: true)
                        connection.getCheckpoints(sessionId)
                    } label: { Image(systemName: "arrow.clockwise") }
                        .accessibilityLabel("Refresh")
                }
                if connection.branchResults[sessionId]?.branch.review == nil,
                   let review = connection.changes[sessionId]?.review {
                    ToolbarItem(placement: .secondaryAction) {
                        Button(review.snapshot == nil ? "Prepare review bookmark" : "Mark reviewed",
                               systemImage: "checkmark") {
                            connection.getChanges(sessionId, review: true, markReviewed: review.snapshot ?? "")
                        }
                        .disabled(connection.state != .connected)
                    }
                }
            }
            .safeAreaInset(edge: .top) {
                SessionBranchBar(sessionId: sessionId)
            }
            .safeAreaInset(edge: .bottom) { bottomBar }
            .waitingSheet(isPresented: $showCommit) {
                CommitSheet(branch: connection.changes[sessionId]?.branch, agent: agent) { message, push in
                    connection.commit(sessionId, message: message, push: push, review: true)
                }
                .presentationDetents([.medium])
            }
            .waitingSheet(item: $revertTarget) { cp in
                RevertPreviewSheet(sessionId: sessionId, agent: agent, seq: cp.seq, title: cp.label, reviewChanges: true)
            }
        }
        .onAppear {
            if !loaded {
                review = ReviewDraft.load(session: sessionId)
                loaded = true
            }
            connection.getChanges(sessionId, review: true)
            connection.getCheckpoints(sessionId)
            if connection.session(sessionId)?.ownBranch != nil { connection.getSessionBranches() }
        }
        .onChange(of: review) { _, r in
            if loaded { r.save(session: sessionId) }
        }
        .waitingSheet(isPresented: $showSendReview, onDismiss: {
            // Sent: back to the conversation, where the review is now your message.
            if sentReview { dismiss() }
        }) {
            SendReviewSheet(review: $review, agent: agent, blocked: notTakingMessages) { text in
                guard connection.sendPrompt(session: sessionId, text: text) else { return false }
                review = ReviewDraft()
                sentReview = true
                return true
            }
        }
        .waitingSheet(item: $editing) { t in
            CommentEditor(target: t, agent: agent) { result in
                review.apply(result, to: t)
            }
            .presentationDetents([.medium, .large])
        }
    }

    private var noChanges: some View {
        ContentUnavailableView("No changes", systemImage: "checkmark.circle",
                               description: Text(connection.commitResult[sessionId] ?? "Nothing uncommitted in this folder."))
    }

    @ViewBuilder private func reviewStatus(_ status: ChangesReviewInfo) -> some View {
        if status.since != nil || status.checksStale == true || status.error != nil {
            Section {
                if let since = status.since {
                    Toggle("Since your last review", isOn: Binding(
                        get: { reviewFilter.isActive(hasBookmark: true) },
                        set: { reviewFilter.preference = $0 }
                    ))
                    reviewDate(since)
                }
                if status.checksStale == true {
                    Label("Checks ran on an older version", systemImage: "exclamationmark.triangle")
                        .font(.subheadline)
                        .foregroundStyle(Theme.attention)
                }
                if let error = status.error {
                    Text(error).font(.subheadline).foregroundStyle(Theme.attention)
                }
            }
        }
    }

    private func reviewDate(_ since: ChangesSinceReview) -> some View {
        let date = Date(timeIntervalSince1970: Double(since.atMs) / 1000)
        let relative = date.formatted(.relative(presentation: .numeric, unitsStyle: .abbreviated))
        let label = since.commit.map { "Reviewed \(relative) at \($0.prefix(7))" } ?? "Reviewed \(relative)"
        return Text(label).font(.caption).foregroundStyle(.secondary)
    }

    /// Why the session can't take the review now, or nil when it can.
    private var notTakingMessages: String? {
        guard let s = connection.session(sessionId) else { return nil }
        if s.status == .done { return "This session has ended. Your comments are kept." }
        if !s.acceptsPrompts { return "This session isn't taking messages from Styrman. Your comments are kept." }
        return nil
    }

    /// Every pending comment, also those whose line is no longer in the diff.
    private func pendingReview(files: [FileDiff]) -> some View {
        Section {
            ForEach(ReviewMessage.sorted(review.comments)) { c in
                let shown = files.contains { f in
                    f.path == c.path && f.lines.contains { ReviewLine($0) == c.anchor }
                }
                Button {
                    editing = ReviewEditTarget(path: c.path, lines: c.lines, existing: c)
                } label: {
                    VStack(alignment: .leading, spacing: 3) {
                        Text(c.place.replacingOccurrences(of: "`", with: ""))
                            .font(.caption.monospaced()).foregroundStyle(.secondary)
                            .lineLimit(1).truncationMode(.head)
                        Text(c.text).font(.subheadline).foregroundStyle(Theme.textPrimary)
                            .multilineTextAlignment(.leading)
                        if !shown {
                            Text("No longer in the diff").font(.caption2).foregroundStyle(Theme.attention)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Comment on \(c.place.replacingOccurrences(of: "`", with: "")): \(c.text)")
                .accessibilityHint("Edit the comment")
                .swipeActions {
                    Button("Delete", role: .destructive) { review.comments.removeAll { $0.id == c.id } }.tint(.red)
                }
                .contextMenu {
                    Button("Edit", systemImage: "pencil") {
                        editing = ReviewEditTarget(path: c.path, lines: c.lines, existing: c)
                    }
                    Button("Delete", systemImage: "trash", role: .destructive) {
                        review.comments.removeAll { $0.id == c.id }
                    }
                }
            }
        } header: {
            Text("Your review")
        } footer: {
            Text("Kept on this device until you send it.")
        }
    }

    /// Send the comments if there are any; otherwise commit (or push what's committed).
    @ViewBuilder private var bottomBar: some View {
        let c = connection.changes[sessionId]
        if !review.comments.isEmpty {
            let n = review.comments.count
            barButton("\(n) comment\(n == 1 ? "" : "s") · Send review") { showSendReview = true }
                .accessibilityHint("Review the message, then send it to \(agent.displayName)")
        } else if connection.committing.contains(sessionId) {
            ProgressView("Committing…")
                .frame(maxWidth: .infinity).padding(.vertical, 14).background(.bar)
        } else if let c, !c.files.isEmpty {
            VStack(spacing: 0) {
                askToReview
                barButton("Commit…") { showCommit = true }
            }
        } else if let ahead = c?.ahead, ahead > 0 {
            barButton(CommitText.push(ahead)) { connection.commit(sessionId, message: "", push: true, review: true) }
        }
    }

    /// "Ask Codex to review these changes": a message to this session's agent, which
    /// asks the other one and tells you what it said.
    @ViewBuilder private var askToReview: some View {
        let current = connection.session(sessionId)
        let others = current.map(AskAnother.agents(for:)) ?? []
        let peerSessions = current.map { AskAnother.others(for: $0, in: connection.sessions) } ?? []
        let send = { (a: AgentKind) in
            if connection.sendPrompt(session: sessionId, text: AskAnother.review(a)) { dismiss() }
        }
        let sendPeer = { (peer: SessionSummary) in
            if connection.sendPrompt(session: sessionId, text: AskAnother.review(with: peer)) { dismiss() }
        }
        if !others.isEmpty || !peerSessions.isEmpty {
            Group {
                if others.count == 1, peerSessions.isEmpty, let a = others.first {
                    Button("Ask \(a.displayName) to review these changes") { send(a) }
                } else {
                    Menu("Ask another agent to review these") {
                        ForEach(others, id: \.self) { a in Button(a.displayName) { send(a) } }
                        if !peerSessions.isEmpty {
                            Section("In other repos") {
                                ForEach(peerSessions) { peer in
                                    Button {
                                        sendPeer(peer)
                                    } label: {
                                        Text("\(AskAnother.repo(of: peer)) · \(peer.agent.displayName)")
                                        if let subtitle = AskAnother.subtitle(of: peer) {
                                            Text(subtitle)
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            .font(.subheadline.weight(.medium))
            .frame(maxWidth: .infinity)
            .padding(.top, 10)
            .background(.bar)
        }
    }

    private func barButton(_ title: String, action: @escaping () -> Void) -> some View {
        VStack(spacing: 0) {
            Divider().overlay(Theme.hairline)
            Button(title, action: action)
                .buttonStyle(StyrmanPrimaryButtonStyle(fullWidth: true))
                .frame(maxWidth: 560)
                .padding(.horizontal, Theme.Spacing.lg).padding(.vertical, Theme.Spacing.sm)
        }
        .frame(maxWidth: .infinity)
        .background(Theme.canvas)
    }
}

/// A commit message, and whether to push as well.
private struct CommitSheet: View {
    let branch: String?
    let agent: AgentKind
    let commit: (String, Bool) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var message = ""
    @AppStorage("commitAlsoPushes") private var push = true
    @FocusState private var focused: Bool

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField("What changed", text: $message, axis: .vertical)
                        .lineLimit(3...8)
                        .focused($focused)
                } footer: {
                    Text("Commits every change in the folder (as `git add -A`), with the Mac's git name and hooks.")
                }
                Toggle(branch.map { "Push \($0)" } ?? "Push", isOn: $push)
            }
            .navigationTitle("Commit")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(push ? "Commit & Push" : "Commit") {
                        commit(message, push)
                        dismiss()
                    }
                    .disabled(message.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    .keyboardShortcut(.defaultAction)
                }
            }
            .onAppear { focused = true }
        }
        .tint(Theme.color(for: agent))
    }
}


extension ReviewLine {
    /// A diff line as a comment quotes it (a gap isn't a line).
    init?(_ l: FileDiff.Line) {
        switch l.kind {
        case .added: self.init(kind: .added, text: l.text, old: l.old, new: l.new)
        case .removed: self.init(kind: .removed, text: l.text, old: l.old, new: l.new)
        case .context: self.init(kind: .context, text: l.text, old: l.old, new: l.new)
        case .gap: return nil
        }
    }
}

/// The comment being written or changed.
struct ReviewEditTarget: Identifiable {
    let id = UUID()
    let path: String
    let lines: [ReviewLine]
    let existing: ReviewComment?
}

extension ReviewDraft {
    mutating func apply(_ text: String, to t: ReviewEditTarget) {
        set(text, path: t.path, lines: t.lines, existing: t.existing?.id)
    }
}

/// One file's diff; tap a line to comment on it, long-press (right-click on the
/// Mac) to comment on several.
struct FileReviewView: View {
    let file: FileDiff
    let agent: AgentKind
    @Binding var review: ReviewDraft
    var readOnly = false
    @State private var editing: ReviewEditTarget?
    /// Where a several-line comment starts, while choosing where it ends.
    @State private var rangeStart: Int?

    var body: some View {
        ScrollView([.vertical, .horizontal]) {
            LazyVStack(alignment: .leading, spacing: 0) {
                ForEach(Array(file.lines.enumerated()), id: \.offset) { i, l in
                    row(l, at: i)
                    if !readOnly, let rl = ReviewLine(l) {
                        ForEach(review.comments(on: file.path, at: rl)) { c in bubble(c) }
                    }
                }
            }
            .padding(.vertical, 8)
        }
        .background(Theme.canvas)
        .navigationTitle((file.path as NSString).lastPathComponent)
        .navigationBarTitleDisplayMode(.inline)
        .safeAreaInset(edge: .top) {
            if let start = rangeStart, let first = ReviewLine(file.lines[start]) {
                HStack(spacing: 8) {
                    Image(systemName: "text.line.first.and.arrowtriangle.forward")
                    Text("From \(lineName(first)): tap the last line")
                        .font(.subheadline)
                    Spacer()
                    Button("Cancel") { rangeStart = nil }
                        .font(.subheadline.weight(.medium))
                        .keyboardShortcut(.cancelAction)
                }
                .padding(.horizontal, Theme.Spacing.lg).padding(.vertical, Theme.Spacing.sm)
                .background(.bar)
            }
        }
        .waitingSheet(item: $editing) { t in
            CommentEditor(target: t, agent: agent) { text in review.apply(text, to: t) }
                .presentationDetents([.medium, .large])
        }
    }

    @ViewBuilder private func row(_ l: FileDiff.Line, at i: Int) -> some View {
        switch l.kind {
        case .gap:
            Text(l.text.isEmpty ? "⋯" : l.text).font(.caption).foregroundStyle(.tertiary)
                .padding(.horizontal, 12).padding(.vertical, 4)
        default:
            if readOnly {
                lineContent(l, inRange: false).textSelection(.enabled)
            } else {
                commentableLine(l, at: i)
            }
        }
    }

    private func commentableLine(_ l: FileDiff.Line, at i: Int) -> some View {
        Button { tapped(i) } label: {
            lineContent(l, inRange: rangeStart == i)
        }
        .buttonStyle(.plain)
        .accessibilityLabel(accessibilityName(l))
        .accessibilityHint(rangeStart == nil ? "Comment on this line" : "End the range here and comment")
        .accessibilityAction(named: "Comment on several lines from here") { rangeStart = i }
        .contextMenu {
            Button("Comment", systemImage: "text.bubble") { rangeStart = nil; comment(i...i) }
            Button("Comment on several lines…", systemImage: "text.line.first.and.arrowtriangle.forward") {
                rangeStart = i
            }
        }
    }

    private func lineContent(_ l: FileDiff.Line, inRange: Bool) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Text(l.new.map(String.init) ?? l.old.map(String.init) ?? "")
                .foregroundStyle(.tertiary).frame(width: 36, alignment: .trailing)
            Text(l.kind == .added ? "+" : l.kind == .removed ? "−" : " ")
                .foregroundStyle(l.kind == .added ? Theme.diffAdded : Theme.diffRemoved)
            Text(l.text.isEmpty ? " " : l.text)
                .foregroundStyle(l.kind == .context ? .secondary : .primary)
                .fixedSize()
        }
        .font(.system(.caption, design: .monospaced))
        .padding(.horizontal, 8).padding(.vertical, 2)
        .frame(minWidth: 0, maxWidth: .infinity, alignment: .leading)
        .background(l.kind == .added ? Theme.diffAdded.opacity(0.14)
                    : l.kind == .removed ? Theme.diffRemoved.opacity(0.14) : .clear)
        .overlay(alignment: .leading) {
            if inRange { Rectangle().fill(Theme.color(for: agent)).frame(width: 3) }
        }
        .contentShape(Rectangle())
    }

    /// A tap comments on the line, or ends a range begun with a long-press.
    private func tapped(_ i: Int) {
        if let start = rangeStart {
            rangeStart = nil
            comment(min(start, i)...max(start, i))
        } else {
            comment(i...i)
        }
    }

    private func comment(_ range: ClosedRange<Int>) {
        let lines = file.lines[range].compactMap(ReviewLine.init)
        guard !lines.isEmpty else { return }
        editing = ReviewEditTarget(path: file.path, lines: lines, existing: nil)
    }

    private func bubble(_ c: ReviewComment) -> some View {
        Button {
            editing = ReviewEditTarget(path: c.path, lines: c.lines, existing: c)
        } label: {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Image(systemName: "text.bubble.fill").foregroundStyle(Theme.color(for: agent))
                VStack(alignment: .leading, spacing: 2) {
                    if c.lines.count > 1, let ref = c.lineRef {
                        Text(ref.capitalized(firstOnly: true)).font(.caption2).foregroundStyle(.secondary)
                    }
                    Text(c.text).foregroundStyle(Theme.textPrimary).multilineTextAlignment(.leading)
                }
            }
            .font(.footnote)
            .padding(.horizontal, 10).padding(.vertical, 8)
            .frame(maxWidth: 340, alignment: .leading)
            .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous).strokeBorder(Theme.hairline))
        }
        .buttonStyle(.plain)
        .padding(.leading, 50).padding(.trailing, 8).padding(.vertical, 4)
        .accessibilityLabel("Your comment on \(c.lineRef ?? "this line"): \(c.text)")
        .accessibilityHint("Edit the comment")
        .accessibilityAction(named: "Delete comment") { review.comments.removeAll { $0.id == c.id } }
        .contextMenu {
            Button("Edit", systemImage: "pencil") {
                editing = ReviewEditTarget(path: c.path, lines: c.lines, existing: c)
            }
            Button("Delete", systemImage: "trash", role: .destructive) {
                review.comments.removeAll { $0.id == c.id }
            }
        }
    }

    private func lineName(_ l: ReviewLine) -> String {
        if let n = l.new { return "line \(n)" }
        if let o = l.old { return "removed line \(o)" }
        return "this line"
    }

    private func accessibilityName(_ l: FileDiff.Line) -> String {
        let what = l.kind == .added ? "Added" : l.kind == .removed ? "Removed" : "Unchanged"
        let n = l.new ?? l.old
        return "\(what)\(n.map { " line \($0)" } ?? ""): \(l.text.trimmingCharacters(in: .whitespaces))"
    }
}

private extension String {
    func capitalized(firstOnly: Bool) -> String { prefix(1).uppercased() + dropFirst() }
}

/// Write, change or delete one comment.
private struct CommentEditor: View {
    let target: ReviewEditTarget
    let agent: AgentKind
    let done: (String) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var text = ""
    @FocusState private var focused: Bool

    private var isNew: Bool { target.existing == nil }
    private var place: String {
        ReviewComment(path: target.path, lines: target.lines, text: "").place.replacingOccurrences(of: "`", with: "")
    }

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 10) {
                    Text(place).font(.caption.monospaced()).foregroundStyle(.secondary)
                    VStack(alignment: .leading, spacing: 0) {
                        ForEach(Array(target.lines.prefix(8).enumerated()), id: \.offset) { _, l in
                            Text((l.kind == .added ? "+ " : l.kind == .removed ? "− " : "  ") + l.text)
                                .lineLimit(1)
                        }
                        if target.lines.count > 8 {
                            Text("… \(target.lines.count - 8) more lines").foregroundStyle(.secondary)
                        }
                    }
                    .font(.system(.caption, design: .monospaced))
                    .padding(8).frame(maxWidth: .infinity, alignment: .leading)
                    .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                    TextField("Your comment (\"rename this\", \"why?\")", text: $text, axis: .vertical)
                        .lineLimit(3...10)
                        .focused($focused)
                        .padding(10)
                        .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                        .overlay(RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous).strokeBorder(Theme.hairline))
                    if !isNew {
                        Button("Delete comment", systemImage: "trash", role: .destructive) {
                            done("")
                            dismiss()
                        }
                        .font(.subheadline)
                        .buttonStyle(.borderless)
                        .padding(.top, 4)
                    }
                }
                .padding()
            }
            .background(Theme.canvas)
            .navigationTitle(isNew ? "Comment" : "Edit comment")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(isNew ? "Add" : "Save") {
                        done(text)
                        dismiss()
                    }
                    .disabled(text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    .keyboardShortcut(.defaultAction)
                }
            }
            .onAppear { text = target.existing?.text ?? ""; focused = true }
        }
        .tint(Theme.color(for: agent))
    }
}

/// The whole review before it goes: request changes or just ask, an overall note,
/// and the message as the agent will get it.
private struct SendReviewSheet: View {
    @Binding var review: ReviewDraft
    let agent: AgentKind
    /// Why it can't go now (the comments stay), or nil.
    let blocked: String?
    /// Sends the message; false if it didn't go.
    let send: (String) -> Bool
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    Picker("Review", selection: $review.kind) {
                        ForEach(ReviewKind.allCases, id: \.self) { Text($0.title).tag($0) }
                    }
                    .pickerStyle(.segmented)
                    .listRowBackground(Color.clear)
                    .listRowInsets(EdgeInsets())
                }
                Section {
                    TextField("Overall note (optional)", text: $review.note, axis: .vertical)
                        .lineLimit(2...6)
                }
                Section("What \(agent.displayName) gets") {
                    ReplyText(raw: ReviewMessage.compose(review), selectable: true)
                }
                if let blocked {
                    Section {
                        Label(blocked, systemImage: "exclamationmark.bubble")
                            .font(.subheadline).foregroundStyle(Theme.attention)
                    }
                }
            }
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            .navigationTitle("Send review")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Send") {
                        if send(ReviewMessage.compose(review)) { dismiss() }
                    }
                    .disabled(blocked != nil || review.comments.isEmpty)
                    .keyboardShortcut(.defaultAction)
                }
            }
        }
        .tint(Theme.color(for: agent))
    }
}
