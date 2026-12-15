import SwiftUI

/// A slim line above the message box while walk mode is on: what it's doing, and
/// the way out.
struct WalkBanner: View {
    let walk: WalkMode

    private var text: String {
        if !walk.headphones, walk.phase == .idle { return "Walk mode: waiting for headphones" }
        if walk.loop.isConfirming, walk.phase == .listening { return "Say “cancel” to abort" }
        return switch walk.phase {
        case .idle: "Walk mode: replies are read, then you answer by voice"
        case .reading: "Walk mode: reading…"
        case .listening: "Listening: pause to send, say “cancel” to drop it"
        case .sending: "Sending…"
        }
    }

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: walk.phase == .listening ? "waveform" : walk.headphones ? "figure.walk" : "headphones")
                .symbolEffect(.variableColor.iterative, isActive: walk.phase == .listening || walk.phase == .reading)
                .foregroundStyle(Theme.accent)
            Text(text)
                .lineLimit(1)
                .minimumScaleFactor(0.85)
                .contentTransition(.opacity)
            Spacer(minLength: 4)
            Button("Turn off") { walk.turnOff() }
                .font(.footnote.weight(.semibold))
                .buttonStyle(.borderless)
        }
        .font(.footnote)
        .foregroundStyle(Theme.textSecondary)
        .padding(.horizontal, 16).padding(.vertical, 8)
        .frame(maxWidth: .infinity)
        .background(Theme.canvas)
        .animation(.easeOut(duration: 0.2), value: walk.phase)
        .accessibilityElement(children: .combine)
    }
}

/// Tells walk mode when the session's turn ends, when it asks for an approval, and
/// when it starts working again. Each fires on the change, not on every redraw.
struct WalkTriggers: ViewModifier {
    /// The latest reply's id while the session waits for you (nil otherwise).
    let turnEnded: String?
    /// The open request on screen, if any.
    let approval: String?
    let working: Bool
    let onTurnEnded: () -> Void
    let onApproval: () -> Void
    let onWorking: () -> Void

    func body(content: Content) -> some View {
        content
            .onChange(of: turnEnded) { _, id in if id != nil { onTurnEnded() } }
            .onChange(of: approval) { _, r in if r != nil { onApproval() } }
            .onChange(of: working) { _, w in if w { onWorking() } }
    }
}
