import SwiftUI

/// Runs Inbox walk mode for the app: it follows the setting (Inbox row and
/// Settings › Voice), so it keeps going when you leave the Inbox. It draws nothing
/// and reads nothing but its own setting.
struct InboxWalkHost: View {
    let machines: Machines
    @AppStorage(InboxWalk.key) private var on = false

    var body: some View {
        Color.clear
            .frame(width: 0, height: 0)
            .onChange(of: on, initial: true) { _, on in
                InboxWalk.shared.setOn(on, machines: machines)
            }
    }
}

/// The switch at the top of the Inbox: read the cards that need you aloud and decide
/// them by voice, with headphones in.
struct InboxWalkRow: View {
    @AppStorage(InboxWalk.key) private var on = false
    @State private var walk = InboxWalk.shared

    var body: some View {
        Toggle(isOn: $on) {
            HStack(spacing: 8) {
                Image(systemName: on ? "figure.walk.motion" : "figure.walk")
                    .foregroundStyle(on ? Theme.accent : Color.secondary)
                VStack(alignment: .leading, spacing: 2) {
                    Text("Walk mode")
                        .font(.subheadline.weight(.semibold))
                    Text(on ? (walk.status.isEmpty ? "Starting" : walk.status)
                         + ". Say approve, deny, a number, next, repeat or stop walking."
                         : "Read each card aloud and answer by voice, with headphones in.")
                        .font(.caption).foregroundStyle(.secondary)
                }
            }
        }
        .padding(.horizontal, Theme.Spacing.md)
        .padding(.vertical, Theme.Spacing.sm)
        .background(Theme.surface, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
        .accessibilityIdentifier("inbox-walk-mode")
    }
}
