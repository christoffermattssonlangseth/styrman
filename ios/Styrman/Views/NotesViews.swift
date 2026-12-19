// Shared notes on the phone: the Notes sections of the Rules sheet (notes per repo
// and everywhere, with who added them; proposals at the top), the note editor, and
// the Inbox card for an agent's proposal.

import SwiftUI

/// What the note editor is for.
enum NoteEditing: Identifiable {
    /// A new note in `scope` ("" = everywhere).
    case new(scope: String)
    case edit(Note)
    /// "Edit, then add" a proposal.
    case accept(Note)

    var id: String {
        switch self {
        case .new(let scope): "new:\(scope)"
        case .edit(let note): "edit:\(note.id)"
        case .accept(let note): "accept:\(note.id)"
        }
    }
}

/// The notes of one Mac, as sections of the Rules sheet's form.
struct NotesSections: View {
    let connection: DaemonConnection
    @Binding var editing: NoteEditing?
    @Binding var addingForRepo: Bool

    private var groups: [NoteBook.Group] { NoteBook.groups(connection.notes) }
    private var global: NoteBook.Group? { groups.first { $0.scope.isEmpty } }
    private var repos: [NoteBook.Group] { groups.filter { !$0.scope.isEmpty } }
    private var canDecide: Bool { connection.canDecideNotes }
    private var connected: Bool { connection.state == .connected }

    var body: some View {
        let proposals = connection.noteProposals
        if !proposals.isEmpty {
            Section {
                ForEach(proposals) { note in
                    NoteProposalRow(connection: connection, note: note, editing: $editing)
                }
            } header: {
                Text("Suggested")
            } footer: {
                Text(canDecide
                     ? "No agent is given a suggestion until you add it."
                     : "An owner or approver decides on suggestions.")
            }
        }

        Section {
            if let global {
                ForEach(global.notes) { note in row(note) }
            } else if connection.notesLoaded || connection.state != .connected {
                Text("No notes for every repo yet")
                    .font(.footnote)
                    .foregroundStyle(Theme.textSecondary)
            } else {
                ProgressView()
            }
            Button {
                editing = .new(scope: "")
            } label: {
                Label(canDecide ? "Add note" : "Suggest a note", systemImage: "plus")
            }
            .disabled(!connected)
        } header: {
            Label("Everywhere", systemImage: "globe")
        } footer: {
            Text("Given to every agent Styrman starts or wraps on \(connection.host.isEmpty ? "your Mac" : connection.host), from its next start. Pinned notes come first.")
        }

        ForEach(repos) { group in
            Section {
                ForEach(group.notes) { note in row(note) }
                Button {
                    editing = .new(scope: group.scope)
                } label: {
                    Label(canDecide ? "Add note" : "Suggest a note", systemImage: "plus")
                }
                .disabled(!connected)
            } header: {
                Label(group.name, systemImage: "folder")
            }
        }

        Section {
            Button {
                addingForRepo = true
            } label: {
                Label("Add notes for a repo…", systemImage: "folder.badge.plus")
            }
            .disabled(!connected)
        } footer: {
            Text("Agents can suggest notes too, when they learn something later agents in a repo should know. They show here and in the Inbox.")
        }
    }

    @ViewBuilder
    private func row(_ note: Note) -> some View {
        Button {
            if canDecide { editing = .edit(note) }
        } label: {
            NoteRowLabel(note: note)
        }
        .buttonStyle(.plain)
        .swipeActions(edge: .trailing) {
            if canDecide {
                Button(role: .destructive) { connection.deleteNote(note) } label: {
                    Label("Delete", systemImage: "trash")
                }
                .tint(.red)
            }
        }
        .swipeActions(edge: .leading) {
            if canDecide {
                Button { connection.editNote(note, pinned: !note.pinned) } label: {
                    Label(note.pinned ? "Unpin" : "Pin", systemImage: note.pinned ? "pin.slash" : "pin")
                }
                .tint(Theme.accent)
            }
        }
        .contextMenu {
            if canDecide {
                Button(note.pinned ? "Unpin" : "Pin", systemImage: note.pinned ? "pin.slash" : "pin") {
                    connection.editNote(note, pinned: !note.pinned)
                }
                Button("Edit", systemImage: "pencil") { editing = .edit(note) }
                Button("Delete", systemImage: "trash", role: .destructive) { connection.deleteNote(note) }
            }
        }
    }
}

/// A note's text, and who added it when.
struct NoteRowLabel: View {
    let note: Note

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                if note.pinned {
                    Image(systemName: "pin.fill")
                        .font(.caption2)
                        .foregroundStyle(Theme.accent)
                        .accessibilityLabel("Pinned")
                }
                Text(note.text)
                    .font(.callout)
                    .foregroundStyle(Theme.textPrimary)
                    .lineLimit(5)
                    .multilineTextAlignment(.leading)
            }
            Text(byline)
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
    }

    private var byline: String {
        let when = SessionCard.ago(Date(timeIntervalSince1970: Double(note.createdMs) / 1000))
        return "\(NoteBook.author(note)) · \(when == "now" ? "just now" : "\(when) ago")"
    }
}

/// A proposal in the Notes sheet: its text, and Add / Edit / Dismiss.
private struct NoteProposalRow: View {
    let connection: DaemonConnection
    let note: Note
    @Binding var editing: NoteEditing?

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            Text(NoteBook.suggestion(note))
                .font(.caption.weight(.semibold))
                .foregroundStyle(Theme.textSecondary)
            Text(note.text)
                .font(.callout)
                .foregroundStyle(Theme.textPrimary)
                .fixedSize(horizontal: false, vertical: true)
            if connection.canDecideNotes {
                HStack(spacing: Theme.Spacing.sm) {
                    Button("Add") { withAnimation(Theme.Motion.snappy) { connection.acceptNote(note) } }
                        .buttonStyle(StyrmanPrimaryButtonStyle())
                    Button("Edit") { editing = .accept(note) }
                        .buttonStyle(StyrmanSecondaryButtonStyle())
                    Button("Dismiss") { withAnimation(Theme.Motion.snappy) { connection.dismissNote(note) } }
                        .buttonStyle(StyrmanSecondaryButtonStyle())
                }
                .disabled(connection.state != .connected)
            }
        }
        .padding(.vertical, 4)
    }
}

/// An agent's proposal in the Inbox: "Claude suggests a note for styrman".
struct NoteProposalCard: View {
    let connection: DaemonConnection
    let note: Note
    /// The Mac's name, when there are several.
    var machine: String? = nil
    var inboxCard = false
    @State private var editing: NoteEditing?

    var body: some View {
        let title = machine.map { "\(NoteBook.suggestion(note)) · \($0)" } ?? NoteBook.suggestion(note)
        let inlineTitle = inboxCard && Theme.selected.isCode
        return VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            HStack(spacing: 6) {
                Image(systemName: "note.text")
                    .font(.caption.weight(.medium))
                    .foregroundStyle(Theme.textSecondary)
                if !inlineTitle {
                    Text(title)
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(Theme.textPrimary)
                }
            }
            Text(note.text)
                .font(.callout)
                .foregroundStyle(Theme.textPrimary)
                .fixedSize(horizontal: false, vertical: true)
            HStack(spacing: Theme.Spacing.sm) {
                Button("Add") {
                    withAnimation(Theme.Motion.snappy) { connection.acceptNote(note) }
                }
                .buttonStyle(StyrmanPrimaryButtonStyle())
                Button("Edit, then add") { editing = .accept(note) }
                    .buttonStyle(StyrmanSecondaryButtonStyle())
                Button("Dismiss") {
                    withAnimation(Theme.Motion.snappy) { connection.dismissNote(note) }
                }
                .buttonStyle(StyrmanSecondaryButtonStyle())
            }
            .disabled(connection.state != .connected)
            Text("Added notes go to every agent in \(note.isGlobal ? "every repo" : note.scopeName) from its next start. See them all in Settings › Notes & rules.")
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard(codeTitle: inboxCard ? title : nil)
        .accessibilityElement(children: .contain)
        .waitingSheet(item: $editing) { item in
            NoteEditorSheet(connection: connection, editing: item)
        }
    }
}

/// Write a new note, change one, or edit a proposal before adding it.
struct NoteEditorSheet: View {
    let connection: DaemonConnection
    let editing: NoteEditing
    @Environment(\.dismiss) private var dismiss
    @State private var text: String
    @State private var pinned: Bool

    init(connection: DaemonConnection, editing: NoteEditing) {
        self.connection = connection
        self.editing = editing
        switch editing {
        case .new:
            _text = State(initialValue: "")
            _pinned = State(initialValue: false)
        case .edit(let note), .accept(let note):
            _text = State(initialValue: note.text)
            _pinned = State(initialValue: note.pinned)
        }
    }

    private var scope: String {
        switch editing {
        case .new(let scope): scope
        case .edit(let note), .accept(let note): note.scope
        }
    }

    private var title: String {
        switch editing {
        case .new: connection.canDecideNotes ? "New note" : "Suggest a note"
        case .edit: "Edit note"
        case .accept: "Edit, then add"
        }
    }

    private var trimmed: String { text.trimmingCharacters(in: .whitespacesAndNewlines) }

    var body: some View {
        NavigationStack {
            Form {
                Section("For") {
                    Label(NoteBook.scopeName(scope), systemImage: scope.isEmpty ? "globe" : "folder")
                    if !scope.isEmpty {
                        Text(scope)
                            .font(.caption)
                            .foregroundStyle(Theme.textSecondary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                }
                Section {
                    TextEditor(text: $text)
                        .frame(minHeight: 140)
                } header: {
                    Text("Note")
                } footer: {
                    if case .accept(let note) = editing {
                        Text("Suggested by \(NoteBook.author(note)). Agents get it from their next start.")
                    } else {
                        Text("Keep it short: a decision, a gotcha, a command that must not be run. Agents get it from their next start.")
                    }
                }
                if connection.canDecideNotes, case .new = editing {
                    Toggle("Pin, so it comes first", isOn: $pinned)
                } else if case .edit = editing {
                    Toggle("Pin, so it comes first", isOn: $pinned)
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
                    Button(saveLabel) {
                        save()
                        dismiss()
                    }
                    .disabled(trimmed.isEmpty || connection.state != .connected)
                }
            }
        }
    }

    private var saveLabel: String {
        switch editing {
        case .new: connection.canDecideNotes ? "Add" : "Suggest"
        case .edit: "Save"
        case .accept: "Add"
        }
    }

    private func save() {
        switch editing {
        case .new(let scope):
            connection.addNote(scope: scope, text: trimmed, pinned: pinned)
        case .edit(let note):
            connection.editNote(note, text: trimmed == note.text ? nil : trimmed,
                                pinned: pinned == note.pinned ? nil : pinned)
        case .accept(let note):
            connection.acceptNote(note, text: trimmed)
        }
    }
}

/// Pick a repo, then write its first note.
struct AddRepoNoteSheet: View {
    let connection: DaemonConnection
    @Environment(\.dismiss) private var dismiss
    @State private var folder: String?
    @State private var browsing: String?
    @State private var text = ""
    @State private var pinned = false

    private var trimmed: String { text.trimmingCharacters(in: .whitespacesAndNewlines) }

    var body: some View {
        NavigationStack {
            Form {
                FolderPickerSections(connection: connection, folder: $folder, browsing: $browsing)
                Section {
                    TextEditor(text: $text)
                        .frame(minHeight: 120)
                } header: {
                    Text("Note")
                } footer: {
                    Text("A folder inside a repo stands for the whole repo. Agents get it from their next start.")
                }
                if connection.canDecideNotes {
                    Toggle("Pin, so it comes first", isOn: $pinned)
                }
            }
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            #if targetEnvironment(macCatalyst)
            .formStyle(.grouped)
            #endif
            .navigationTitle("Notes for a repo")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(connection.canDecideNotes ? "Add" : "Suggest") {
                        guard let folder else { return }
                        connection.addNote(scope: folder, text: trimmed, pinned: pinned)
                        dismiss()
                    }
                    .disabled(folder == nil || trimmed.isEmpty || connection.state != .connected)
                }
            }
            .onAppear { connection.listFolders(nil) }
        }
    }
}
