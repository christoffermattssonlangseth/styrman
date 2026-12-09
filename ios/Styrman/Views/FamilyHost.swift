import SwiftUI

/// A session and its crew in one place: going to a helper, the lead or the asker
/// (from the crew strip or a "helping" chip) swaps the session here instead of
/// pushing a screen, and slides the way the strip reads: to someone on the right
/// of the one you're on, the new one comes in from the right; back to someone on
/// the left, from the left. A session that isn't in the strip (another machine's,
/// or past the "+n") opens the old way, with `elsewhere`.
struct FamilyHost: View {
    let start: String
    let elsewhere: (String) -> Void
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var current: String?
    @State private var from: Edge = .trailing

    var body: some View {
        let id = current ?? start
        ZStack {
            SessionDetailView(sessionId: id)
                .id(id)
                .transition(reduceMotion ? .opacity : .asymmetric(
                    insertion: .move(edge: from),
                    removal: .move(edge: from == .trailing ? .leading : .trailing)))
        }
        .clipped()
        .environment(\.openInFamily) { go(to: $0, from: id) }
    }

    private func go(to target: String, from here: String) {
        guard target != here else { return }
        guard connection.sessions.contains(where: { $0.id == target }),
              let crew = CrewGraph.build(for: here, in: connection.sessions,
                                         timelineFor: { connection.timeline(for: $0) }),
              let a = crew.position(of: here), let b = crew.position(of: target)
        else { return elsewhere(target) }
        // The edge first, on its own update, so the leaving view also slides the
        // new way (a view takes the transition it last had when it's removed).
        from = Self.edge(from: a, to: b)
        DispatchQueue.main.async {
            withAnimation(.smooth(duration: 0.35)) { current = target }
        }
    }

    /// Pure: which side the next session comes in from, by strip positions.
    nonisolated static func edge(from a: Int, to b: Int) -> Edge { b > a ? .trailing : .leading }
}
