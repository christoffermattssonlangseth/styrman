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
                VStack(spacing: 22) {
                    if !connected {
                        Label("Not connected to your Mac. What you write is saved as an idea, ready for when you're back.",
                              systemImage: "lightbulb.max")
                            .font(.footnote)
                            .foregroundStyle(Theme.attention)
                    }
                    composer
                    if let s = pickedSession { LatestReply(session: s) { open(s.id) } }
                    tiles
                }
                .padding(.horizontal, 24).padding(.top, 28).padding(.bottom, 24)
                .frame(maxWidth: 980)
                .frame(maxWidth: .infinity)
            }
        }
        .background(CommandBackground())
        .onAppear {
            if pickedSession == nil { picked = order.first?.id }
            focused = true
        }
        .onChange(of: order.map(\.id)) { _, ids in
            if let p = picked, !ids.contains(p) { picked = ids.first }
            if picked == nil { picked = ids.first }
            also.formIntersection(ids)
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
        }
        focused = true
    }

    private var header: some View {
        HStack {
            Label("Command", systemImage: "sparkles").font(.headline)
            Spacer()
            Button(action: close) { Label("Chats", systemImage: "bubble.left.and.bubble.right") }
                .buttonStyle(.bordered)
        }
        .padding(.horizontal, 20).padding(.vertical, 12)
    }

    // MARK: The message box

    private var targets: [SessionSummary] {
        ([picked].compactMap { $0 } + also.sorted()).compactMap { id in order.first { $0.id == id } }
            .filter(\.acceptsPrompts)
    }

    private var composer: some View {
        let tints = targets.map { Theme.color(for: $0.agent) }
        let stroke = tints.isEmpty ? [Color.primary.opacity(0.15), Color.primary.opacity(0.15)]
            : tints.count == 1 ? [tints[0], tints[0]] : tints
        return VStack(alignment: .leading, spacing: 8) {
            TextField(placeholder, text: $text, axis: .vertical)
                .textFieldStyle(.plain)
                .font(.title3)
                .lineLimit(2...10)
                .focused($focused)
                #if targetEnvironment(macCatalyst)
                // Return sends; Shift-Return starts a new line (as in the chats).
                .onChange(of: text) { old, new in
                    guard ReturnKey.typed(old: old, new: new), !ReturnKey.newLineHeld else { return }
                    text = old
                    send()
                }
                #endif
            HStack(spacing: 8) {
                IdeasButton(folder: pickedSession?.cwd,
                            machine: pickedSession.flatMap { machines.connection(for: $0.id).credentials?.deviceId }) { idea in
                    text = text.isEmpty ? idea : text + "\n" + idea
                    focused = true
                }
                Text(toLine).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                Spacer()
                Button(action: send) {
                    Image(systemName: connected ? "arrow.up" : "lightbulb.max.fill").font(.body.weight(.bold))
                        .frame(width: 38, height: 38)
                        .background(canSend ? AnyShapeStyle(Theme.solid) : AnyShapeStyle(Color.primary.opacity(0.12)), in: Circle())
                        .foregroundStyle(canSend ? Theme.onSolid : .secondary)
                }
                .buttonStyle(.plain)
                .disabled(!canSend)
                .keyboardShortcut(.return, modifiers: .command)
                .accessibilityLabel(!connected ? "Save as idea" : targets.count > 1 ? "Send to \(targets.count) agents" : "Send")
            }
        }
        .padding(.horizontal, 20).padding(.top, 18).padding(.bottom, 10)
        .background(Theme.surface.opacity(0.85), in: RoundedRectangle(cornerRadius: 24, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 24, style: .continuous)
            .strokeBorder(LinearGradient(colors: stroke, startPoint: .leading, endPoint: .trailing).opacity(0.8),
                          lineWidth: 1.5))
        .shadow(color: (tints.first ?? .clear).opacity(0.18), radius: 24, y: 8)
        .frame(maxWidth: 760)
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
        for s in targets {
            _ = machines.connection(for: s.id).sendPrompt(session: s.id, text: text)
        }
        text = ""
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
        VStack(alignment: .leading, spacing: 8) {
            row(s, main: true)
            if !tile.helpers.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(tile.helpers) { h in row(h, main: false) }
                }
                .padding(.leading, 10)
                .overlay(alignment: .leading) {
                    Rectangle().fill(Color.primary.opacity(0.12)).frame(width: 1)
                }
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Theme.surface.opacity(inTile ? 1 : 0.6), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 16, style: .continuous)
            .strokeBorder(on ? tint : inTile ? tint.opacity(0.5) : Color.primary.opacity(0.08), lineWidth: on ? 2 : 1))
        .shadow(color: on ? tint.opacity(0.3) : .clear, radius: 14)
        .scaleEffect(inTile ? 1.0 : 0.98)
        .animation(.snappy(duration: 0.18), value: inTile)
    }

    private func row(_ s: SessionSummary, main: Bool) -> some View {
        let tint = Theme.color(for: s.agent)
        let on = picked == s.id || also.contains(s.id)
        return Button {
            pick(s.id, Self.adding)
        } label: {
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    StatusDot(session: s)
                    Text(main ? CommandView.label(s) : "\(s.agent.displayName)\(s.name.map { " · \($0)" } ?? "")")
                        .font(main ? .subheadline.weight(.semibold) : .footnote.weight(on ? .semibold : .regular))
                        .lineLimit(1)
                    Spacer(minLength: 4)
                    if let n = numbers[s.id], n <= 9 {
                        Text("⌘\(n)").font(.caption2.monospaced()).foregroundStyle(.tertiary)
                    }
                }
                if main || on {
                    Text(line(s)).font(.caption).foregroundStyle(.secondary).lineLimit(2)
                }
            }
            .padding(.vertical, main ? 0 : 3).padding(.horizontal, main ? 0 : 6)
            .background(!main && on ? tint.opacity(0.18) : .clear, in: RoundedRectangle(cornerRadius: 8))
            .contentShape(Rectangle())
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
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 6) {
                        Circle().fill(Theme.color(for: session.agent)).frame(width: 7, height: 7)
                        Text(CommandView.label(session))
                        Text(reply.at, format: .relative(presentation: .named)).foregroundStyle(.tertiary)
                        Spacer()
                        Text("Open chat").foregroundStyle(.tertiary)
                    }
                    .font(.caption.weight(.medium)).foregroundStyle(.secondary)
                    ReplyText(raw: reply.text)
                        .frame(maxHeight: 220, alignment: .top)
                        .clipped()
                        .multilineTextAlignment(.leading)
                }
                .padding(16)
                .frame(maxWidth: 760, alignment: .leading)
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
