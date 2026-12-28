// Notes (what rules became), given to agents at SessionStart: global notes and
// per-repo notes, per paired machine, with agents' suggestions on top; then the
// approval rules. A Mac whose Styrman predates notes shows its old rules here.

import SwiftUI

struct RulesView: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    @State private var machine: DaemonConnection?
    @State private var editing: RuleEdit?
    @State private var addingFolder = false
    @State private var noteEditing: NoteEditing?
    @State private var addingRepoNote = false
    @State private var showJobs = false
    @State private var showForms = false

    private var connection: DaemonConnection { machine ?? machines.current }

    private var machineSelection: Binding<ObjectIdentifier> {
        Binding(
            get: { ObjectIdentifier(connection) },
            set: { id in
                guard let picked = machines.all.first(where: { ObjectIdentifier($0) == id }),
                      picked !== connection else { return }
                machine = picked
                picked.getNotes()
                picked.getRules()
                picked.getAllowRules()
            }
        )
    }

    private var globalRule: Rule? { connection.rules.first(where: \.isGlobal) }
    private var folderRules: [Rule] {
        connection.rules.filter { !$0.isGlobal }.sorted { $0.scope < $1.scope }
    }

    var body: some View {
        NavigationStack {
            Form {
                if machines.several {
                    Section("Machine") {
                        if machines.all.count > 3 {
                            Picker("Machine", selection: machineSelection) { machineOptions }
                                .pickerStyle(.menu)
                        } else {
                            Picker("Machine", selection: machineSelection) { machineOptions }
                                .pickerStyle(.segmented)
                                .listRowBackground(Color.clear)
                        }
                    }
                }

                if connection.notesSupported {
                    NotesSections(connection: connection, editing: $noteEditing, addingForRepo: $addingRepoNote)
                } else {
                    legacyRuleSections
                }

                Section {
                    Button("Jobs", systemImage: "clock.arrow.circlepath") { showJobs = true }
                    Button("Forms", systemImage: "list.bullet.rectangle") { showForms = true }
                }

                // Personal mode: always-allow rules learned from your approvals.
                if !connection.teamModeSupported {
                    AllowRulesSection(connection: connection)
                    SavedAnswersSection(connection: connection)
                }

                if connection.teamModeSupported {
                    workspaceApprovals
                }
            }
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            #if targetEnvironment(macCatalyst)
            .formStyle(.grouped)
            #endif
            .navigationTitle(connection.notesSupported ? "Notes" : "Rules")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
            }
            .onAppear {
                connection.getNotes()
                if !connection.notesSupported { connection.getRules() }
            }
            .waitingSheet(isPresented: $showForms) {
                FormsView { id, connection in
                    showForms = false
                    dismiss()
                    machines.request(id, on: connection)
                }
            }
            .waitingSheet(isPresented: $showJobs) {
                JobsView { id, connection in
                    showJobs = false
                    dismiss()
                    machines.request(id, on: connection)
                }
            }
            .waitingSheet(item: $editing) { item in
                RuleEditorSheet(connection: connection, scope: item.scope, initialText: item.text, revision: item.revision)
            }
            .waitingSheet(isPresented: $addingFolder) {
                AddFolderRuleSheet(connection: connection)
            }
            .waitingSheet(item: $noteEditing) { item in
                NoteEditorSheet(connection: connection, editing: item)
            }
            .waitingSheet(isPresented: $addingRepoNote) {
                AddRepoNoteSheet(connection: connection)
            }
        }
    }

    /// The rules of a Mac whose Styrman predates notes.
    @ViewBuilder
    private var legacyRuleSections: some View {
        Section {
            Button {
                editing = RuleEdit(scope: "", text: globalRule?.text ?? "", revision: globalRule?.revision)
            } label: {
                VStack(alignment: .leading, spacing: 4) {
                    HStack {
                        Label("Everywhere", systemImage: "globe")
                            .foregroundStyle(.primary)
                        Spacer()
                        Image(systemName: "chevron.right")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.tertiary)
                    }
                    if let text = globalRule?.text, !text.isEmpty {
                        Text(text)
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                            .lineLimit(3)
                    } else {
                        Text("No global rules yet")
                            .font(.footnote)
                            .foregroundStyle(.tertiary)
                    }
                }
            }
            .disabled(connection.state != .connected)
        } header: {
            Text("Global")
        } footer: {
            Text("Given to every agent Styrman starts or wraps on \(machines.several ? connection.host : "your Mac"). Rules apply from an agent's next start.")
        }

        Section {
            if !connection.rulesLoaded && connection.state == .connected {
                ProgressView()
            } else if folderRules.isEmpty {
                Text("No folder rules yet")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(folderRules) { rule in
                    Button {
                        editing = RuleEdit(scope: rule.scope, text: rule.text, revision: rule.revision)
                    } label: {
                        VStack(alignment: .leading, spacing: 3) {
                            HStack {
                                Label(rule.scopeName, systemImage: "folder")
                                    .foregroundStyle(.primary)
                                    .lineLimit(1)
                                Spacer()
                                Image(systemName: "chevron.right")
                                    .font(.caption.weight(.semibold))
                                    .foregroundStyle(.tertiary)
                            }
                            Text(rule.scope)
                                .font(.caption2)
                                .foregroundStyle(.tertiary)
                                .lineLimit(1)
                                .truncationMode(.middle)
                            Text(rule.text)
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                                .lineLimit(3)
                        }
                    }
                    .swipeActions(edge: .trailing) {
                        Button(role: .destructive) {
                            connection.setRule(scope: rule.scope, text: "", revision: rule.revision)
                        } label: {
                            Label("Delete", systemImage: "trash")
                        }
                        .tint(.red)
                    }
                }
            }
            Button {
                addingFolder = true
            } label: {
                Label("Add folder rule…", systemImage: "folder.badge.plus")
            }
            .disabled(connection.state != .connected)
        } header: {
            Text("By folder")
        } footer: {
            Text("Added after global rules when an agent starts in that folder or a subfolder.")
        }
    }

    private var workspaceApprovals: some View {
        Section {
            NavigationLink {
                WorkspaceRulesView(connection: connection)
            } label: {
                HStack {
                    Label("Approval rules", systemImage: "checkmark.shield")
                        .foregroundStyle(.primary)
                    Spacer()
                    let total = connection.teamWorkspaces.reduce(0) { $0 + $1.rules.count }
                    if total > 0 {
                        Text("\(total)")
                            .font(.caption.weight(.semibold)).monospacedDigit()
                            .foregroundStyle(Theme.textSecondary)
                    }
                }
            }
        } header: {
            Text("Workspace approvals")
        } footer: {
            Text("Per-workspace auto-allow, member, approver-only, and deny rules for agent permission requests.")
        }
    }

    @ViewBuilder
    private var machineOptions: some View {
        ForEach(machines.all.indices, id: \.self) { i in
            let m = machines.all[i]
            Text(m.host).tag(ObjectIdentifier(m))
        }
    }
}

private struct RuleEdit: Identifiable {
    let scope: String
    let text: String
    let revision: Int64?
    var id: String { scope }
}

private struct RuleEditorSheet: View {
    let connection: DaemonConnection
    let scope: String
    let revision: Int64?
    @Environment(\.dismiss) private var dismiss
    @State private var text: String

    init(connection: DaemonConnection, scope: String, initialText: String, revision: Int64?) {
        self.connection = connection
        self.scope = scope
        self.revision = revision
        _text = State(initialValue: initialText)
    }

    private var title: String {
        scope.isEmpty ? "Global rules" : URL(fileURLWithPath: scope).lastPathComponent
    }

    var body: some View {
        NavigationStack {
            Form {
                if !scope.isEmpty {
                    Section("Folder") {
                        Text(scope)
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                }
                Section {
                    TextEditor(text: $text)
                        .frame(minHeight: 180)
                } header: {
                    Text("Instructions")
                } footer: {
                    Text("Leave empty to delete. Rules apply from an agent's next start.")
                }
            }
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            #if targetEnvironment(macCatalyst)
            .formStyle(.grouped)
            #endif
            .navigationTitle(title)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save") {
                        connection.setRule(scope: scope, text: text.trimmingCharacters(in: .whitespacesAndNewlines),
                                           revision: revision)
                        dismiss()
                    }
                    .disabled(connection.state != .connected)
                }
            }
        }
    }
}

private struct AddFolderRuleSheet: View {
    let connection: DaemonConnection
    @Environment(\.dismiss) private var dismiss
    @State private var folder: String?
    @State private var browsing: String?
    @State private var text = ""

    var body: some View {
        NavigationStack {
            Form {
                FolderPickerSections(connection: connection, folder: $folder, browsing: $browsing)
                Section {
                    TextEditor(text: $text)
                        .frame(minHeight: 140)
                } header: {
                    Text("Instructions")
                } footer: {
                    Text("Rules apply from an agent's next start.")
                }
            }
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            #if targetEnvironment(macCatalyst)
            .formStyle(.grouped)
            #endif
            .navigationTitle("Add folder rule")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save") {
                        guard let folder else { return }
                        connection.setRule(scope: folder, text: text.trimmingCharacters(in: .whitespacesAndNewlines))
                        dismiss()
                    }
                    .disabled(folder == nil || text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || connection.state != .connected)
                }
            }
            .onAppear { connection.listFolders(nil) }
        }
    }
}

/// Shared folder browser sections (recent + directory walk), matching NewSessionView.
struct FolderPickerSections: View {
    let connection: DaemonConnection
    @Binding var folder: String?
    @Binding var browsing: String?

    var body: some View {
        let listing = connection.folders
        Section("Folder") {
            if let folder, let listing {
                Label(listing.display(folder), systemImage: "folder.fill")
                    .foregroundStyle(Theme.accent)
            } else if let folder {
                Label(URL(fileURLWithPath: folder).lastPathComponent, systemImage: "folder.fill")
                    .foregroundStyle(Theme.accent)
            } else {
                Text("Choose a folder below").foregroundStyle(.secondary)
            }
        }

        if let listing, !listing.recent.isEmpty, browsing == nil || browsing == listing.home {
            Section("Recent") {
                ForEach(listing.recent, id: \.self) { p in
                    row(name: listing.display(p), path: p, repo: true, canOpen: false)
                }
            }
        }

        if let listing {
            Section(listing.display(listing.path)) {
                if let parent = listing.parent {
                    Button {
                        open(parent)
                    } label: {
                        Label("Up to \(listing.display(parent))", systemImage: "arrow.turn.left.up")
                    }
                }
                Button {
                    folder = listing.path
                } label: {
                    Label("Use \(listing.display(listing.path))",
                          systemImage: folder == listing.path ? "checkmark.circle.fill" : "circle")
                }
                ForEach(listing.entries) { e in
                    row(name: e.name, path: e.path, repo: e.isRepo, canOpen: true)
                }
            }
        } else if connection.state == .connected {
            Section { ProgressView() }
        }
    }

    private func open(_ path: String) {
        browsing = path
        connection.listFolders(path)
    }

    @ViewBuilder
    private func row(name: String, path: String, repo: Bool, canOpen: Bool) -> some View {
        HStack {
            Button {
                folder = path
            } label: {
                HStack {
                    Image(systemName: folder == path ? "checkmark.circle.fill" : repo ? "shippingbox" : "folder")
                        .foregroundStyle(folder == path ? Theme.accent : .secondary)
                        .frame(width: 22)
                    Text(name).foregroundStyle(.primary).lineLimit(1).truncationMode(.middle)
                }
            }
            .buttonStyle(.plain)
            Spacer()
            if canOpen {
                Button {
                    open(path)
                } label: {
                    Image(systemName: "chevron.right").foregroundStyle(.tertiary)
                }
                .buttonStyle(.borderless)
                .accessibilityLabel("Open \(name)")
            }
        }
    }
}
