// Command: one message box in the middle, your agents as tiles beneath it, grouped
// by repo, each with its helpers inside it. One tile is highlighted: that's who you
// talk to. ⌘1…⌘9 pick a tile, ⌘↑/⌘↓ move along them (on the Mac); tap one anywhere.
// The highlighted agent's latest reply sits under the box. The chats stay as they
// were: open one from its tile.

import SwiftUI

struct CommandView: View {
    @Environment(Machines.self) private var machines
    /// Open a session's chat (leaves Command).
    let open: (String) -> Void
    /// Back to the chats.
    let close: () -> Void
    @State private var text = ""
    /// The highlighted agent.
    @State private var picked: String?
    /// Others the next message also goes to (⇧-click on the Mac).
    @State private var also: Set<String> = []
    /// Names of the agents the draft was addressed to, kept after one ends so it can be named.
    @State private var labels: [String: String] = [:]
    @FocusState private var focused: Bool

    private var connected: Bool { machines.all.contains { $0.state == .connected } }

    /// A repo and the agents working in it (helpers under the agent that started them).
    struct Group: Identifiable {
        let id: String
        let name: String
        let tiles: [Tile]
    }

    struct Tile: Identifiable {
        let session: SessionSummary
        let helpers: [SessionSummary]
        var id: String { session.id }
    }

    /// Running sessions, by repo (the folder's name), repos with someone working first.
    private var groups: [Group] {
        let running = machines.sessions.filter { $0.status != .done }
        let ids = Set(running.map(\.id))
        // A helper goes under its asker when that's running; otherwise it's a tile.
        let tops = running.filter { $0.helperOf.map { !ids.contains($0) } ?? true }
        let byRepo = Dictionary(grouping: tops) { $0.cwd ?? "" }
        return byRepo.map { cwd, sessions in
            Group(id: cwd,
                  name: cwd.isEmpty ? "Elsewhere" : (cwd as NSString).lastPathComponent,
                  tiles: sessions.sorted { $0.createdMs < $1.createdMs }.map { s in
                      Tile(session: s, helpers: running.filter { $0.helperOf == s.id }
                          .sorted { $0.createdMs < $1.createdMs })
                  })
        }
        .sorted { a, b in
            let aw = a.tiles.contains { $0.session.status == .working }
            let bw = b.tiles.contains { $0.session.status == .working }
            if aw != bw { return aw }
            return a.name.localizedCaseInsensitiveCompare(b.name) == .orderedAscending
        }
    }

    /// Every pickable agent in the order shown: each tile, then its helpers.
    private var order: [SessionSummary] {
        groups.flatMap { $0.tiles.flatMap { [$0.session] + $0.helpers } }
    }

    private var pickedSession: SessionSummary? {
        picked.flatMap { id in order.first { $0.id == id } }
    }

    var body: some View {
        VStack(spacing: 0) {
            header
            ScrollView {
                VStack(spacing: Theme.Spacing.lg) {
                    if !connected {
                        Label("Not connected to your Mac. What you write is saved as an idea, ready for when you're back.",
                              systemImage: "lightbulb.max")
                            .font(.footnote)
                            .foregroundStyle(Theme.attention)
                    }
                    composer
                    departedNotice
                    if let s = pickedSession { LatestReply(session: s) { open(s.id) } }
                    tiles
                }
                .padding(.horizontal, Theme.Spacing.lg).padding(.top, Theme.Spacing.md).padding(.bottom, Theme.Spacing.lg)
                .frame(maxWidth: 960)
                .frame(maxWidth: .infinity)
            }
        }
        .background(Theme.canvas.ignoresSafeArea())
        .onAppear {
            rememberLabels()
            if pickedSession == nil { picked = order.first?.id }
            focused = true
        }
        .onChange(of: order.map(\.id)) { _, ids in
            rememberLabels()
            // A draft keeps who it was written for; an agent that left is flagged (see
            // `departed`), not swapped for another. Without a draft, move on as before.
            if Self.hasDraft(text) {
                if picked == nil { picked = ids.first }
            } else {
                repairPicks(ids)
            }
        }
        .onChange(of: Self.hasDraft(text)) { _, drafting in
            if !drafting { repairPicks(order.map(\.id)) }
        }
        // The menu bar's ⌘1…⌘9 and ⌘↑/⌘↓ move the highlight here.
        .onChange(of: machines.macCommand?.id) { _, _ in
            let ids = order.map(\.id)
            switch machines.macCommand?.command {
            case .open(let n): if ids.indices.contains(n - 1) { pick(ids[n - 1]) }
            case .step(let by):
                guard !ids.isEmpty else { break }
                let i = picked.flatMap { ids.firstIndex(of: $0) }
                    .map { min(max($0 + by, 0), ids.count - 1) } ?? 0
                pick(ids[i])
            default: break
            }
        }
    }

    private func pick(_ id: String, adding: Bool = false) {
        if adding, id != picked {
            if also.contains(id) { also.remove(id) } else { also.insert(id) }
        } else {
            picked = id
            also.remove(id)
            // Picking someone is the explicit retarget: those who left are dropped.
            also.formIntersection(order.map(\.id))
        }
        focused = true
    }

    static func hasDraft(_ text: String) -> Bool {
        !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private func rememberLabels() {
        for s in order { labels[s.id] = Self.label(s) }
    }

    /// The old rule, when nothing is being written: the first agent stands in for a gone one.
    private func repairPicks(_ ids: [String]) {
        if let p = picked, !ids.contains(p) { picked = ids.first }
        if picked == nil { picked = ids.first }
        also.formIntersection(ids)
    }

    /// Who the draft is for, in the order chosen.
    static func recipients(picked: String?, also: Set<String>) -> [String] {
        [picked].compactMap { $0 } + also.sorted()
    }

    /// Intended recipients no longer running.
    static func departed(picked: String?, also: Set<String>, running: [String]) -> [String] {
        recipients(picked: picked, also: also).filter { !running.contains($0) }
    }

    private var departed: [String] {
        guard Self.hasDraft(text) else { return [] }
        return Self.departed(picked: picked, also: also, running: order.map(\.id))
    }

    /// Explicit retarget: forget those who left; the first agent left takes their place
    /// when nobody else was addressed.
    private func dropDeparted() {
        let gone = Set(departed)
        also.subtract(gone)
        if let p = picked, gone.contains(p) { picked = also.sorted().first ?? order.first?.id }
        if let p = picked { also.remove(p) }
    }

    private var header: some View {
        HStack {
            Label("Command", systemImage: "sparkles")
                .font(.headline.weight(.semibold))
                .foregroundStyle(Theme.textPrimary)
            Spacer()
            Button(action: close) {
                Label("Chats", systemImage: "bubble.left.and.bubble.right")
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(Theme.textPrimary)
                    .padding(.horizontal, 12).padding(.vertical, 6)
                    .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
            }
            .buttonStyle(.plain)
        }
        .padding(.horizontal, Theme.Spacing.lg).padding(.vertical, 10)
    }

    // MARK: The message box

    private var targets: [SessionSummary] {
        ([picked].compactMap { $0 } + also.sorted()).compactMap { id in order.first { $0.id == id } }
            .filter(\.acceptsPrompts)
    }

    private var composer: some View {
        let tints = targets.map { Theme.color(for: $0.agent) }
        let border = tints.count == 1 ? tints[0].opacity(0.65) : Theme.hairline
        return VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            // The Mac: Return sends; Shift-Return starts a new line (as in the chats).
            MessageField(placeholder: placeholder, text: $text, lines: 2...10, focus: $focused,
                         onReturn: { send() })
            HStack(spacing: Theme.Spacing.sm) {
                IdeasButton(folder: pickedSession?.cwd,
                            machine: pickedSession.flatMap { machines.connection(for: $0.id).credentials?.deviceId }) { idea in
                    text = text.isEmpty ? idea : text + "\n" + idea
                    focused = true
                }
                Text(toLine).font(.caption).foregroundStyle(Theme.textSecondary).lineLimit(1)
                Spacer()
                Button(action: send) {
                    Image(systemName: connected ? "arrow.up" : "lightbulb.max.fill")
                        .font(.subheadline.weight(.semibold))
                        .frame(width: 34, height: 34)
                        .background(canSend ? Theme.solid : Theme.bubble, in: Circle())
                        .foregroundStyle(canSend ? Theme.onSolid : Theme.textSecondary)
                }
                .buttonStyle(.plain)
                .disabled(!canSend)
                .keyboardShortcut(.return, modifiers: .command)
                .accessibilityLabel(!connected ? "Save as idea" : targets.count > 1 ? "Send to \(targets.count) agents" : "Send")
            }
        }
        .padding(.horizontal, Theme.Spacing.lg).padding(.top, 14).padding(.bottom, 10)
        .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.Radius.composer, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: Theme.Radius.composer, style: .continuous)
            .strokeBorder(border, lineWidth: tints.count == 1 ? 1.5 : 1))
        .frame(maxWidth: 720)
    }

    /// Under the box: who the draft was for and has left. Nothing is sent to anyone else.
    @ViewBuilder
    private var departedNotice: some View {
        let gone = departed
        if !gone.isEmpty {
            let names = gone.map { labels[$0] ?? "An agent" }.joined(separator: ", ")
            VStack(alignment: .leading, spacing: 6) {
                Label("\(names) ended. Your draft is still addressed to \(gone.count == 1 ? "it" : "them"); it won't go to anyone else.",
                      systemImage: "exclamationmark.triangle")
                    .font(.footnote)
                    .foregroundStyle(Theme.attention)
                Button("Send it to someone else", action: dropDeparted)
                    .font(.footnote.weight(.semibold))
                    .disabled(order.isEmpty)
            }
            .frame(maxWidth: 720, alignment: .leading)
        }
    }

    private var placeholder: String {
        if !connected { return "Write an idea for later…" }
        guard let s = targets.first else { return order.isEmpty ? "No running agents" : "Pick an agent below" }
        return targets.count > 1 ? "Ask \(targets.count) agents at once…" : "Message \(Self.label(s))…"
    }

    private var toLine: String {
        if !connected { return "Saved on this device" }
        switch targets.count {
        case 0: return ""
        case 1: return "To \(Self.label(targets[0]))"
        default: return "To " + targets.map(Self.label).joined(separator: ", ")
        }
    }

    private var canSend: Bool {
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return false }
        return !connected || !targets.isEmpty
    }

    private func send() {
        guard canSend else { return }
        // Offline: kept as an idea on this device, for the highlighted agent's repo.
        guard connected else {
            IdeasStore.shared.add(text, folder: pickedSession?.cwd,
                                  machine: pickedSession.flatMap { machines.connection(for: $0.id).credentials?.deviceId })
            text = ""
            return
        }
        var delivered: [String] = []
        for s in targets where machines.connection(for: s.id).sendPrompt(session: s.id, text: text) {
            delivered.append(s.id)
        }
        // Anyone the draft was for and it did not reach (they left, or the send was
        // refused) keeps it: the text stays, addressed to just them.
        let unsent = Self.unsent(Self.recipients(picked: picked, also: also), delivered: delivered)
        if unsent.isEmpty {
            text = ""
        } else {
            picked = unsent.first
            also = Set(unsent.dropFirst())
        }
    }

    /// The intended recipients a send did not reach, in order.
    static func unsent(_ intended: [String], delivered: [String]) -> [String] {
        intended.filter { !delivered.contains($0) }
    }

    // MARK: The tiles

    private var tiles: some View {
        let numbers = Dictionary(order.enumerated().map { ($1.id, $0 + 1) }, uniquingKeysWith: { a, _ in a })
        return VStack(alignment: .leading, spacing: 18) {
            if order.isEmpty {
                Text("No running agents. Start a session from the chats.")
                    .font(.footnote).foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity)
            }
            ForEach(groups) { g in
                VStack(alignment: .leading, spacing: 8) {
                    Label(g.name, systemImage: "folder")
                        .font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                        .textCase(.uppercase)
                    LazyVGrid(columns: [GridItem(.adaptive(minimum: 260), spacing: 12, alignment: .top)],
                              alignment: .leading, spacing: 12) {
                        ForEach(g.tiles) { t in
                            AgentTile(tile: t, numbers: numbers, picked: picked, also: also,
                                      pick: { id, adding in pick(id, adding: adding) },
                                      open: open)
                        }
                    }
                }
            }
        }
    }

    static func label(_ s: SessionSummary) -> String {
        let place = s.name ?? s.title ?? s.cwd.map { ($0 as NSString).lastPathComponent } ?? "session"
        return "\(s.agent.displayName) · \(place)"
    }
}

/// An agent and its helpers: status, what it's doing, its number. Highlighted when
/// it's who you're talking to.
private struct AgentTile: View {
    let tile: CommandView.Tile
    let numbers: [String: Int]
    let picked: String?
    let also: Set<String>
    let pick: (String, Bool) -> Void
    let open: (String) -> Void

    var body: some View {
        let s = tile.session
        let tint = Theme.color(for: s.agent)
        let on = picked == s.id || also.contains(s.id)
        let inTile = picked.map { p in p == s.id || tile.helpers.contains { $0.id == p } } ?? false
        let accentBar: Color? = s.status == .needsApproval ? Theme.attention : (s.status == .error ? Theme.error : nil)
        let shape = RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous)
        VStack(alignment: .leading, spacing: 0) {
            row(s, main: true)
            if !tile.helpers.isEmpty {
                ForEach(tile.helpers) { h in
                    Divider().overlay(Theme.hairline).padding(.leading, 24)
                    row(h, main: false)
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Theme.surface, in: shape)
        .overlay(shape.strokeBorder(on ? tint : inTile ? tint.opacity(0.55) : Theme.hairline, lineWidth: on ? 1.5 : 1))
        .overlay(alignment: .leading) {
            if let accentBar {
                Rectangle().fill(accentBar).frame(width: 3)
            }
        }
        .clipShape(shape)
        .animation(Theme.Motion.snappy, value: inTile)
    }

    private func row(_ s: SessionSummary, main: Bool) -> some View {
        let tint = Theme.color(for: s.agent)
        let on = picked == s.id || also.contains(s.id)
        return Button {
            pick(s.id, Self.adding)
        } label: {
            if main {
                HStack(alignment: .center, spacing: Theme.Spacing.md) {
                    AgentSquareAvatar(agent: s.agent, size: 36, radius: 10)
                    VStack(alignment: .leading, spacing: 4) {
                        HStack(spacing: 6) {
                            Text(s.name ?? s.repoName)
                                .font(.headline.weight(.semibold))
                                .foregroundStyle(Theme.textPrimary)
                                .lineLimit(1)
                            Spacer(minLength: 4)
                            if let n = numbers[s.id], n <= 9 {
                                Text("⌘\(n)")
                                    .font(.caption2.monospaced())
                                    .foregroundStyle(.tertiary)
                            }
                        }
                        SessionStatusPill(
                            status: s.status,
                            agent: s.agent,
                            activity: s.activity,
                            resting: s.isResting
                        )
                    }
                }
                .padding(Theme.Spacing.md)
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            } else {
                HStack(spacing: Theme.Spacing.sm) {
                    AgentSquareAvatar(agent: s.agent, size: 24, radius: 7)
                    Text("\(s.agent.displayName)\(s.name.map { " · \($0)" } ?? "")")
                        .font(.subheadline.weight(on ? .semibold : .medium))
                        .foregroundStyle(Theme.textPrimary)
                        .lineLimit(1)
                    Spacer(minLength: 4)
                    if s.status == .working {
                        WorkingHelm(color: tint).frame(width: 14, height: 14)
                    } else if s.status == .needsApproval {
                        Image(systemName: "hand.raised.fill").font(.caption2).foregroundStyle(Theme.attention)
                    } else if s.status == .error {
                        Image(systemName: "exclamationmark.circle.fill").font(.caption2).foregroundStyle(Theme.error)
                    }
                    if let n = numbers[s.id], n <= 9 {
                        Text("⌘\(n)")
                            .font(.caption2.monospaced())
                            .foregroundStyle(.tertiary)
                    }
                }
                .padding(.leading, 24).padding(.trailing, Theme.Spacing.md).padding(.vertical, 8)
                .background(on ? tint.opacity(0.14) : .clear)
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
        }
        .buttonStyle(.plain)
        .contextMenu {
            Button("Open chat") { open(s.id) }
        }
        .accessibilityAddTraits(on ? .isSelected : [])
        .accessibilityHint("Talk to this agent")
    }

    private func line(_ s: SessionSummary) -> String {
        switch s.status {
        case .working: s.activity ?? Seaway.label(nil)
        case .needsApproval: "Needs your approval"
        case .waiting: s.helperOf != nil ? "Done, waiting" : "Waiting for you"
        default: s.activity ?? "Idle"
        }
    }

    /// ⇧ held: add this agent to the message instead of switching to it.
    @MainActor static var adding: Bool {
        #if targetEnvironment(macCatalyst)
        return ReturnKey.newLineHeld
        #else
        return false
        #endif
    }
}

private struct StatusDot: View {
    let session: SessionSummary
    var body: some View {
        if session.status == .working {
            WorkingHelm(color: Theme.color(for: session.agent)).frame(width: 16)
        } else {
            Circle().fill(color).frame(width: 7, height: 7).frame(width: 16)
        }
    }
    private var color: Color {
        switch session.status {
        case .needsApproval: Theme.attention
        case .waiting: session.helperOf == nil ? Theme.attention : .gray
        default: .gray
        }
    }
}

/// The highlighted agent's latest reply, under the message box; tap to open the chat.
private struct LatestReply: View {
    @Environment(Machines.self) private var machines
    let session: SessionSummary
    let open: () -> Void

    private var reply: (text: String, at: Date)? {
        let tl = machines.connection(for: session.id).timeline(for: session.id)
        for item in tl.items.reversed() {
            if case .assistant(_, let text, let at) = item { return (text, at) }
        }
        return nil
    }

    var body: some View {
        if let reply {
            Button(action: open) {
                VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                    HStack(spacing: Theme.Spacing.sm) {
                        AgentSquareAvatar(agent: session.agent, size: 24, radius: 7)
                        Text(session.name ?? session.repoName)
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                            .lineLimit(1)
                        Text("·").foregroundStyle(.tertiary)
                        Text(reply.at, format: .relative(presentation: .named))
                            .font(.caption)
                            .foregroundStyle(Theme.textSecondary)
                        Spacer()
                        Text("Open chat")
                            .font(.caption.weight(.medium))
                            .foregroundStyle(Theme.textSecondary)
                    }
                    ReplyText(raw: reply.text)
                        .frame(maxHeight: 200, alignment: .top)
                        .clipped()
                        .multilineTextAlignment(.leading)
                }
                .padding(Theme.Spacing.lg)
                .frame(maxWidth: 720, alignment: .leading)
                .styrmanCard()
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityHint("Opens this session's chat")
        }
    }
}

/// A quiet background with a faint glow: deep in dark mode, soft in light.
private struct CommandBackground: View {
    @Environment(\.colorScheme) private var scheme

    var body: some View {
        let dark = scheme == .dark
        ZStack {
            dark ? Color(red: 0.05, green: 0.05, blue: 0.07) : Color(red: 0.97, green: 0.97, blue: 0.99)
            RadialGradient(colors: [Color(red: 0.45, green: 0.38, blue: 0.85).opacity(dark ? 0.3 : 0.12), .clear],
                           center: .top, startRadius: 10, endRadius: 600)
        }
        .ignoresSafeArea()
    }
}
