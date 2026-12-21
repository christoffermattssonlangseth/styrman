// Ideas: things to have an agent do later, written down anywhere, connected or not.
// They're kept on this device (never sent anywhere until you choose to), sit behind
// the lightbulb beside the message box, and go out from there: into the message box,
// straight to an agent, or into a folder's task queue on the Mac.

import SwiftUI

struct Idea: Codable, Identifiable, Hashable {
    var id = UUID().uuidString.lowercased()
    var text: String
    var created = Date()
    /// The project it's for. With a folder it goes to that Mac, which gives it to the
    /// agents that start there.
    var folder: String?
    /// The paired Mac the folder is on (its device id).
    var machine: String?
    /// The Mac has it.
    var synced = false
    /// A night tried it ("tried 9 Dec, branch ready"), as the Mac says.
    var tried: String?

    var folderName: String? { folder.map { ($0 as NSString).lastPathComponent } }

    /// For the repo a session in `cwd` works in: its folder is `cwd` or one above it
    /// (the Mac keeps ideas under the repo's root), or below it.
    func belongs(to cwd: String) -> Bool {
        guard let folder else { return false }
        return folder == cwd || cwd.hasPrefix(folder + "/") || folder.hasPrefix(cwd + "/")
    }
}

/// Ideas on this device. Those with a folder are copied to its Mac when connected
/// (the Mac's list wins for those); the rest stay here until given one.
@MainActor @Observable
final class IdeasStore {
    static let shared = IdeasStore()
    private static let key = "ideas.v2"

    private(set) var ideas: [Idea] = []
    /// To reach the Macs (set by the app).
    @ObservationIgnored weak var machines: Machines?

    private init() {
        if let data = UserDefaults.standard.data(forKey: Self.key),
           let saved = try? JSONDecoder().decode([Idea].self, from: data) {
            ideas = saved
        }
    }

    func add(_ text: String, folder: String? = nil, machine: String? = nil) {
        let t = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !t.isEmpty else { return }
        ideas.append(Idea(text: t, folder: folder, machine: folder == nil ? nil : machine))
        save()
        push()
    }

    func remove(_ idea: Idea) {
        ideas.removeAll { $0.id == idea.id }
        save()
        if idea.synced, let c = connection(idea.machine) { c.sendIdeas(.deleteIdea(id: idea.id)) }
    }

    func update(_ idea: Idea, text: String) {
        guard let i = ideas.firstIndex(where: { $0.id == idea.id }) else { return }
        ideas[i].text = text
        ideas[i].synced = false
        save()
        push()
    }

    /// Gives an idea a folder (on a Mac), or takes it away.
    func move(_ idea: Idea, to folder: String?, machine: String?) {
        guard let i = ideas.firstIndex(where: { $0.id == idea.id }) else { return }
        if ideas[i].synced, let c = connection(ideas[i].machine) { c.sendIdeas(.deleteIdea(id: idea.id)) }
        ideas[i].folder = folder
        ideas[i].machine = folder == nil ? nil : machine
        ideas[i].synced = false
        save()
        push()
    }

    /// A Mac's list: what it has is synced (added, changed or removed elsewhere, as
    /// on the Mac); what's here for it and not yet sent stays and goes.
    func received(_ list: [RemoteIdea], machine: String) {
        let remote = Dictionary(list.map { ($0.id, $0) }, uniquingKeysWith: { a, _ in a })
        var out: [Idea] = []
        var seen = Set<String>()
        for idea in ideas {
            guard idea.machine == machine else { out.append(idea); continue }
            if let r = remote[idea.id] {
                seen.insert(r.id)
                var i = idea
                if idea.synced || i.text == r.text { i.text = r.text; i.folder = r.folder; i.synced = true }
                i.tried = r.tried
                out.append(i)
            } else if !idea.synced {
                out.append(idea)
            }
        }
        for r in list where !seen.contains(r.id) {
            out.append(Idea(id: r.id, text: r.text, created: Date(timeIntervalSince1970: Double(r.createdMs) / 1000),
                            folder: r.folder, machine: machine, synced: true, tried: r.tried))
        }
        ideas = out.sorted { $0.created < $1.created }
        save()
        push()
    }

    /// Sends the ideas a connected Mac doesn't have yet.
    func push() {
        for idea in ideas where !idea.synced {
            guard let folder = idea.folder, let c = connection(idea.machine), c.state == .connected else { continue }
            c.sendIdeas(.saveIdea(RemoteIdea(id: idea.id, folder: folder, text: idea.text,
                                             createdMs: Int64(idea.created.timeIntervalSince1970 * 1000))))
        }
    }

    private func connection(_ machine: String?) -> DaemonConnection? {
        guard let machine else { return nil }
        return machines?.all.first { $0.credentials?.deviceId == machine }
    }

    private func save() {
        if let data = try? JSONEncoder().encode(ideas) { UserDefaults.standard.set(data, forKey: Self.key) }
    }
}

#if !os(macOS)
/// The lightbulb beside the message box: how many ideas wait, and the list behind it.
struct IdeasButton: View {
    @Environment(\.textSizing) private var textSizing
    /// The folder new ideas are for (the open session's), if any.
    var folder: String?
    /// The Mac that folder is on.
    var machine: String?
    /// Puts an idea's text in the message box this sits beside.
    var use: ((String) -> Void)?
    @State private var store = IdeasStore.shared
    @State private var showing = false

    /// The count for this folder when there is one, else all.
    private var count: Int {
        guard let folder else { return store.ideas.count }
        return store.ideas.filter { $0.belongs(to: folder) }.count
    }

    var body: some View {
        Button { showing = true } label: {
            HStack(spacing: 3) {
                Image(systemName: count == 0 ? "lightbulb" : "lightbulb.max.fill")
                if count > 0 {
                    Text("\(count)").font(.caption.weight(.semibold)).monospacedDigit()
                }
            }
            .font(.callout.weight(.medium))
            .foregroundStyle(count == 0 ? Theme.textSecondary : Theme.attention)
            .padding(.horizontal, 8)
            .frame(minWidth: 34, minHeight: 34)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(count == 0 ? "Ideas" : "Ideas, \(count) waiting")
        .help("Ideas for later")
        .popover(isPresented: $showing) {
            IdeasList(folder: folder, machine: machine,
                      use: use.map { use in { text in use(text); showing = false } })
                .frame(minWidth: 360, idealWidth: 420, minHeight: 380, idealHeight: 520)
                .carryingTextSize(textSizing)
                .presentationCompactAdaptation(.sheet)
        }
    }
}

/// A folder an idea can be for, on one of the paired Macs.
struct IdeaFolder: Hashable {
    let path: String
    let machine: String?
    var name: String { (path as NSString).lastPathComponent }
}

/// The ideas by project, a box to add one, and where each can go.
struct IdeasList: View {
    var folder: String?
    var machine: String?
    var use: ((String) -> Void)?
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    @State private var store = IdeasStore.shared
    @State private var draft = ""
    @State private var target: IdeaFolder?
    @State private var editing: Idea?
    @FocusState private var adding: Bool
    @AppStorage("ideas.lastFolder") private var lastFolder = ""
    @AppStorage("ideas.lastMachine") private var lastMachine = ""

    private var connected: Bool { machines.all.contains { $0.state == .connected } }
    private var reachable: [SessionSummary] {
        machines.sessions.filter { $0.status != .done && $0.helperOf == nil && $0.acceptsPrompts }
    }
    /// Folders with a session in them, or an idea already.
    private var folders: [IdeaFolder] {
        var seen = Set<String>()
        var out: [IdeaFolder] = []
        for s in machines.sessions {
            guard let cwd = s.cwd, seen.insert(cwd).inserted else { continue }
            out.append(IdeaFolder(path: cwd, machine: machines.connection(for: s.id).credentials?.deviceId))
        }
        for i in store.ideas {
            guard let f = i.folder, seen.insert(f).inserted else { continue }
            out.append(IdeaFolder(path: f, machine: i.machine))
        }
        return out.sorted { $0.name.localizedCaseInsensitiveCompare($1.name) == .orderedAscending }
    }

    /// Projects, the open one first; ideas without a folder last. In a session: only
    /// its repo's.
    private var groups: [(title: String, folder: String?, ideas: [Idea])] {
        let shown = folder.map { f in store.ideas.filter { $0.belongs(to: f) } } ?? store.ideas
        let by = Dictionary(grouping: shown, by: \.folder)
        var keys = by.keys.compactMap { $0 }.sorted {
            if $0 == folder { return true }
            if $1 == folder { return false }
            return ($0 as NSString).lastPathComponent.localizedCaseInsensitiveCompare(($1 as NSString).lastPathComponent) == .orderedAscending
        }.map(Optional.some)
        if by[nil] != nil { keys.append(nil) }
        return keys.map { k in
            (k.map { ($0 as NSString).lastPathComponent } ?? "No project yet", k, (by[k] ?? []).reversed())
        }
    }

    var body: some View {
        NavigationStack {
            List {
                Section {
                    TextField("An idea, a task for later…", text: $draft, axis: .vertical)
                        .lineLimit(1...6)
                        .focused($adding)
                        .onSubmit(add)
                    HStack {
                        if folder == nil {
                            folderMenu(target?.name ?? "No project", systemImage: "folder") { target = $0 }
                        } else if let target {
                            Label(target.name, systemImage: "folder").font(.subheadline).foregroundStyle(.secondary)
                        }
                        Spacer()
                        Button("Add", action: add)
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(Theme.onSolid)
                            .padding(.horizontal, 14).padding(.vertical, 7)
                            .background(Theme.solid, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                            .buttonStyle(.plain)
                            .disabled(draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                            .opacity(draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? 0.45 : 1)
                    }
                } footer: {
                    Text(footer)
                }
                ForEach(groups, id: \.title) { g in
                    Section(g.title) {
                        ForEach(g.ideas) { idea in row(idea) }
                    }
                }
            }
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            .navigationTitle(folder.map { "Ideas · \(($0 as NSString).lastPathComponent)" } ?? "Ideas")
            #if !targetEnvironment(macCatalyst)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } } }
            #endif
            .overlay {
                if groups.isEmpty && draft.isEmpty {
                    ContentUnavailableView("No ideas yet", systemImage: "lightbulb",
                                           description: Text("Write things down whenever they come to you, even offline."))
                        .padding(.top, 160)
                        .allowsHitTesting(false)
                }
            }
            .waitingSheet(item: $editing) { idea in EditIdea(idea: idea) }
            .onAppear {
                if let folder {
                    target = IdeaFolder(path: folder, machine: machine)
                } else if !lastFolder.isEmpty {
                    target = IdeaFolder(path: lastFolder, machine: lastMachine.isEmpty ? nil : lastMachine)
                }
            }
        }
    }

    private var footer: String {
        if !connected {
            return "Not connected to your Mac. Ideas are kept on this device and go to the Mac when you're back."
        }
        return "Ideas with a project are kept on the Mac too, and every new agent there knows them. It won't start on one unless you ask (\"do idea 2\")."
    }

    private func folderMenu(_ title: String, systemImage: String, pick: @escaping (IdeaFolder?) -> Void) -> some View {
        Menu {
            ForEach(folders, id: \.self) { f in
                Button(f.name) { pick(f) }
            }
            Divider()
            Button("No project") { pick(nil) }
        } label: {
            Label(title, systemImage: systemImage).font(.subheadline)
        }
        .menuStyle(.button)
        .buttonStyle(.bordered)
    }

    private func row(_ idea: Idea) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(idea.text).lineLimit(5)
            if let tried = idea.tried {
                Label(tried, systemImage: "moon.stars")
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
            }
            HStack(spacing: 10) {
                syncLabel(idea)
                Text(idea.created, format: .relative(presentation: .named))
                    .font(.caption).foregroundStyle(.tertiary)
                Spacer()
                if let use {
                    Button("Use") { use(idea.text) }
                        .font(.caption.weight(.semibold))
                }
                Menu {
                    if connected && !reachable.isEmpty {
                        Section("Send now to") {
                            ForEach(reachable) { s in
                                Button("\(s.agent.displayName) · \(Self.place(s))") {
                                    if machines.connection(for: s.id).sendPrompt(session: s.id, text: idea.text) {
                                        store.remove(idea)
                                    }
                                }
                            }
                        }
                    }
                    if connected, let f = idea.folder {
                        Button {
                            machines.current.addTask(folder: f, text: idea.text)
                            store.remove(idea)
                        } label: { Label("Queue as a task", systemImage: "checklist") }
                    }
                    Menu("Project") {
                        ForEach(folders, id: \.self) { f in
                            Button(f.name) { store.move(idea, to: f.path, machine: f.machine) }
                        }
                        Divider()
                        Button("No project") { store.move(idea, to: nil, machine: nil) }
                    }
                    Button("Edit") { editing = idea }
                    Button("Copy") { UIPasteboard.general.string = idea.text }
                    Button("Delete", role: .destructive) { store.remove(idea) }
                } label: {
                    Image(systemName: "ellipsis.circle").font(.body)
                }
                .menuStyle(.button)
                .buttonStyle(.borderless)
                .accessibilityLabel("Idea actions")
            }
        }
        .padding(.vertical, 2)
        .swipeActions {
            Button("Delete", role: .destructive) { store.remove(idea) }.tint(.red)
        }
    }

    /// Where the idea is: only here, or on the Mac (where agents see it).
    @ViewBuilder private func syncLabel(_ idea: Idea) -> some View {
        if idea.synced {
            Label("On the Mac", systemImage: "checkmark.icloud").foregroundStyle(.green)
                .font(.caption).labelStyle(.titleAndIcon)
        } else if idea.folder != nil {
            Label("Goes to the Mac when connected", systemImage: "clock.arrow.circlepath").foregroundStyle(Theme.attention)
                .font(.caption)
        } else {
            Label("Only here", systemImage: "iphone").foregroundStyle(.secondary).font(.caption)
        }
    }

    private func add() {
        store.add(draft, folder: target?.path, machine: target?.machine ?? machines.current.credentials?.deviceId)
        lastFolder = target?.path ?? ""
        lastMachine = target?.machine ?? ""
        draft = ""
        adding = true
    }

    static func place(_ s: SessionSummary) -> String {
        s.name ?? s.cwd.map { ($0 as NSString).lastPathComponent } ?? s.title ?? "session"
    }
}

private struct EditIdea: View {
    let idea: Idea
    @Environment(\.dismiss) private var dismiss
    @State private var text = ""

    var body: some View {
        NavigationStack {
            TextEditor(text: $text)
                .padding()
                .navigationTitle("Edit idea")
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
                    ToolbarItem(placement: .confirmationAction) {
                        Button("Save") { IdeasStore.shared.update(idea, text: text); dismiss() }
                            .disabled(text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }
                }
        }
        .onAppear { text = idea.text }
    }
}
#endif
