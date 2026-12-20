// The small pieces of saved Inbox views: the "N new" chip and the editor sheet. The
// state lives in InboxView and SavedViewList.

import SwiftUI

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
    let repoOptions: [InboxViewOption]
    let machineOptions: [InboxViewOption]
    let save: (SavedInboxView) -> Void
    let cancel: () -> Void

    @State private var name: String
    @State private var kinds: Set<InboxCardKind>
    @State private var repos: Set<String>
    @State private var machines: Set<String>

    init(initial: SavedInboxView, repoOptions: [InboxViewOption], machineOptions: [InboxViewOption],
         save: @escaping (SavedInboxView) -> Void, cancel: @escaping () -> Void) {
        self.initial = initial
        // What the view already names stays listed, even when nothing is waiting there now.
        let knownRepos = Set(repoOptions.map(\.id))
        let knownMachines = Set(machineOptions.map(\.id))
        self.repoOptions = (repoOptions + initial.repos.filter { !knownRepos.contains($0) }
            .map { InboxViewOption(id: $0, title: $0) }).sorted { $0.title < $1.title }
        self.machineOptions = (machineOptions + initial.machines.filter { !knownMachines.contains($0) }
            .map { InboxViewOption(id: $0, title: "Unpaired Mac") }).sorted { $0.title < $1.title }
        self.save = save
        self.cancel = cancel
        _name = State(initialValue: initial.name)
        _kinds = State(initialValue: initial.kinds)
        _repos = State(initialValue: initial.repos)
        _machines = State(initialValue: initial.machines)
    }

    private var machineNames: [String: String] {
        Dictionary(machineOptions.map { ($0.id, $0.title) }, uniquingKeysWith: { first, _ in first })
    }

    private var suggested: String {
        SavedInboxViews.suggestedName(repos: repos, kinds: kinds, machines: machines, machineNames: machineNames)
    }

    private var finalName: String {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? suggested : trimmed
    }

    var body: some View {
        NavigationStack {
            Form {
                Section("Name") {
                    TextField(suggested, text: $name)
                }
                Section("Cards") {
                    ForEach(InboxCardKind.allCases) { kind in
                        toggleRow(kind.title, isOn: kinds.contains(kind)) { kinds.formSymmetricDifference([kind]) }
                    }
                }
                if !repoOptions.isEmpty {
                    Section("Repos") {
                        ForEach(repoOptions) { repo in
                            toggleRow(repo.title, isOn: repos.contains(repo.id)) { repos.formSymmetricDifference([repo.id]) }
                        }
                    }
                }
                if !machineOptions.isEmpty {
                    Section("Machines") {
                        ForEach(machineOptions) { machine in
                            toggleRow(machine.title, isOn: machines.contains(machine.id)) { machines.formSymmetricDifference([machine.id]) }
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
