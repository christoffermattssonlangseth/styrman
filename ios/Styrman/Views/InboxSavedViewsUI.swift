// The small pieces of saved Inbox views: the menu at the top, the "N new" chip and the
// editor sheet. The state lives in InboxView.

import SwiftUI

/// "All" or a saved view, with a menu to switch, save, edit and delete.
struct InboxViewMenu: View {
    let views: [SavedInboxView]
    let selectedId: String?
    let select: (String?) -> Void
    let create: () -> Void
    let edit: (SavedInboxView) -> Void
    let delete: (SavedInboxView) -> Void

    private var active: SavedInboxView? { views.first { $0.id == selectedId } }

    var body: some View {
        HStack {
            Menu {
                Button { select(nil) } label: {
                    if active == nil { Label("All", systemImage: "checkmark") } else { Text("All") }
                }
                ForEach(views) { view in
                    Button { select(view.id) } label: {
                        if view.id == active?.id { Label(view.name, systemImage: "checkmark") } else { Text(view.name) }
                    }
                }
                Divider()
                Button("Save a view…", systemImage: "plus", action: create)
                if let active {
                    Button("Edit “\(active.name)”…", systemImage: "pencil") { edit(active) }
                    Button("Delete “\(active.name)”", systemImage: "trash", role: .destructive) { delete(active) }
                }
            } label: {
                Label(active?.name ?? "All", systemImage: "line.3.horizontal.decrease.circle")
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(Theme.textSecondary)
                    .lineLimit(1)
                    .padding(.vertical, 6)
                    .contentShape(Rectangle())
            }
            .accessibilityIdentifier("inbox-views-menu")
            .accessibilityLabel("Inbox view: \(active?.name ?? "All")")
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 4)
    }
}

/// A quiet "3 new" capsule: cards that arrived while you were looking wait behind it.
struct InboxNewChip: View {
    let count: Int
    let merge: () -> Void

    var body: some View {
        Button(action: merge) {
            Text("\(count) new")
                .font(.footnote.weight(.semibold))
                .foregroundStyle(Theme.onSolid)
                .padding(.horizontal, 14)
                .padding(.vertical, 7)
                .background(Theme.solid, in: Capsule())
                .shadow(color: .black.opacity(0.15), radius: 4, y: 2)
        }
        .buttonStyle(.plain)
        .padding(.top, 8)
        .accessibilityLabel("\(count) new in the Inbox. Show them.")
        .accessibilityIdentifier("inbox-new-chip")
    }
}

/// Name and filters for a saved view. Nothing picked in a group means any.
struct SavedInboxViewEditor: View {
    let initial: SavedInboxView
    let repoOptions: [String]
    let machineOptions: [String]
    let save: (SavedInboxView) -> Void
    let cancel: () -> Void

    @State private var name: String
    @State private var kinds: Set<InboxCardKind>
    @State private var repos: Set<String>
    @State private var machines: Set<String>

    init(initial: SavedInboxView, repoOptions: [String], machineOptions: [String],
         save: @escaping (SavedInboxView) -> Void, cancel: @escaping () -> Void) {
        self.initial = initial
        self.repoOptions = Array(Set(repoOptions).union(initial.repos)).sorted()
        self.machineOptions = Array(Set(machineOptions).union(initial.machines)).sorted()
        self.save = save
        self.cancel = cancel
        _name = State(initialValue: initial.name)
        _kinds = State(initialValue: initial.kinds)
        _repos = State(initialValue: initial.repos)
        _machines = State(initialValue: initial.machines)
    }

    private var finalName: String {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? SavedInboxViews.suggestedName(repos: repos, kinds: kinds, machines: machines) : trimmed
    }

    var body: some View {
        NavigationStack {
            Form {
                Section("Name") {
                    TextField(SavedInboxViews.suggestedName(repos: repos, kinds: kinds, machines: machines), text: $name)
                }
                Section("Cards") {
                    ForEach(InboxCardKind.allCases) { kind in
                        toggleRow(kind.title, isOn: kinds.contains(kind)) { kinds.formSymmetricDifference([kind]) }
                    }
                }
                if !repoOptions.isEmpty {
                    Section("Repos") {
                        ForEach(repoOptions, id: \.self) { repo in
                            toggleRow(repo, isOn: repos.contains(repo)) { repos.formSymmetricDifference([repo]) }
                        }
                    }
                }
                if !machineOptions.isEmpty {
                    Section("Machines") {
                        ForEach(machineOptions, id: \.self) { machine in
                            toggleRow(machine, isOn: machines.contains(machine)) { machines.formSymmetricDifference([machine]) }
                        }
                    }
                }
                Section {
                    EmptyView()
                } footer: {
                    Text("Leave a group empty to include everything in it.")
                }
            }
            .navigationTitle("Inbox view")
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel", action: cancel) }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save") {
                        save(SavedInboxView(id: initial.id, name: finalName, repos: repos, kinds: kinds, machines: machines))
                    }
                }
            }
        }
    }

    private func toggleRow(_ title: String, isOn: Bool, toggle: @escaping () -> Void) -> some View {
        Button(action: toggle) {
            HStack {
                Text(title).foregroundStyle(Theme.textPrimary)
                Spacer()
                if isOn { Image(systemName: "checkmark").foregroundStyle(Theme.accent) }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(isOn ? .isSelected : [])
    }
}
