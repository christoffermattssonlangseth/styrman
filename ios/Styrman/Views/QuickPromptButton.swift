// QuickPromptButton: the capsule that sends the saved quick prompt with one tap.
// Shared by the session composer, Inbox and brief replies; one saved prompt
// (@AppStorage QuickPrompt.key). Long-press / right-click edits it.

import SwiftUI

struct QuickPromptButton: View {
    var disabled: Bool
    var send: (String) -> Void

    @AppStorage(QuickPrompt.key) private var quickPrompt = QuickPrompt.defaultValue
    @State private var editing = false
    @State private var draft = ""

    var body: some View {
        let prompt = QuickPrompt.text(quickPrompt)
        Button {
            send(prompt)
        } label: {
            Text(prompt)
                .font(.caption2.weight(.medium))
                .foregroundStyle(Theme.textSecondary)
                .lineLimit(1).truncationMode(.tail)
                .frame(maxWidth: 140)
                .padding(.horizontal, 8).padding(.vertical, 3)
                .background(Theme.bubble, in: Capsule())
                .padding(.vertical, 5)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(disabled)
        .contextMenu {
            Button { draft = prompt; editing = true } label: {
                Label("Edit quick prompt…", systemImage: "pencil")
            }
        }
        .alert("Quick prompt", isPresented: $editing) {
            TextField("All good?", text: $draft)
            Button("Save") { quickPrompt = QuickPrompt.edited(draft, keeping: prompt) }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("Sent with one tap, without touching what you have typed.")
        }
        .accessibilityLabel("Send quick prompt: \(prompt)")
    }
}
