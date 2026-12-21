// QuickPromptButton: the small icon that sends the first saved quick prompt with one tap.
// Shared by the session composer, Inbox and brief replies; one saved list
// (@AppStorage QuickPrompt.listKey). Long-press / right-click lists all prompts
// (choosing one sends it) and "Edit prompts…".

import SwiftUI

struct QuickPromptButton: View {
    @Environment(\.textSizing) private var textSizing
    var disabled: Bool
    var send: (String) -> Void

    @AppStorage(QuickPrompt.listKey) private var stored = ""
    @State private var editing = false

    var body: some View {
        let prompts = QuickPrompt.list(stored: stored)
        let first = prompts[0]
        Button {
            send(first)
        } label: {
            // A small icon; the prompt itself shows in the long-press menu and on hover.
            Image(systemName: "checkmark.bubble")
                .font(.footnote)
                .foregroundStyle(Theme.textSecondary)
                .padding(.horizontal, 4).padding(.vertical, 5)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help("Send \u{201C}\(first)\u{201D}")
        .disabled(disabled)
        .contextMenu {
            ForEach(prompts, id: \.self) { prompt in
                Button(prompt) { send(prompt) }
                    .disabled(disabled)
            }
            Divider()
            Button { editing = true } label: {
                Label("Edit prompts…", systemImage: "pencil")
            }
        }
        .sheet(isPresented: $editing) {
            QuickPromptEditor(stored: $stored)
                .carryingTextSize(textSizing)
        }
        .accessibilityLabel("Send quick prompt: \(first)")
        .accessibilityAction(named: "Edit prompts") { editing = true }
    }
}

private struct QuickPromptEditor: View {
    @Binding var stored: String
    @Environment(\.dismiss) private var dismiss
    @State private var prompts: [String] = []
    @State private var newText = ""

    var body: some View {
        NavigationStack {
            List {
                Section {
                    ForEach(prompts, id: \.self) { Text($0) }
                        .onDelete { prompts.remove(atOffsets: $0) }
                        .onMove { prompts.move(fromOffsets: $0, toOffset: $1) }
                }
                Section("Add") {
                    HStack {
                        TextField("New prompt", text: $newText)
                            .onSubmit(add)
                        Button("Add", action: add)
                            .disabled(newText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }
                }
            }
            #if !targetEnvironment(macCatalyst)
            .environment(\.editMode, .constant(.active))
            #endif
            .navigationTitle("Quick prompts")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { save(); dismiss() }
                }
            }
        }
        .onAppear { prompts = QuickPrompt.list(stored: stored) }
        .onDisappear(perform: save)
    }

    private func add() {
        prompts = QuickPrompt.adding(newText, to: prompts)
        newText = ""
    }

    private func save() { stored = QuickPrompt.encode(prompts) }
}
