import SwiftUI

/// A session and the agents near it in one place: its crew (helpers, the lead, the
/// asker) and the other agents working in the same folder. Going to one of them
/// (from the crew strip, a "helping" chip, or on the Mac the sidebar) swaps the
/// session here instead of pushing a screen, with a short glide the way they sit:
/// to the crew strip's right (or a newer agent in the folder) it comes in from the
/// right, otherwise from the left. The boat and the crew strip above stay put; only
/// the conversation moves. Anyone else opens the old way, with `elsewhere`.
struct FamilyHost: View {
    let start: String
    let elsewhere: (String) -> Void
    /// Told which session is showing after a swap from inside (the Mac's sidebar
    /// highlights it).
    var onShow: ((String) -> Void)? = nil
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var current: String?
    @State private var from: Edge = .trailing

    /// How far the conversation travels: a glide, not a whole screen (a full-width
    /// slide of a long conversation looked heavy and stuttered).
    private static let travel: CGFloat = 56

    var body: some View {
        let id = current ?? start
        VStack(spacing: 0) {
            header(for: id)
            ZStack {
                SessionDetailView(sessionId: id, familyHeader: false)
                    .id(id)
                    .transition(transition)
            }
            .clipped()
        }
        // The clip keeps the glide inside the view, but it also cuts the
        // conversation's background off at the safe area: with the keyboard down,
        // the strip by the home indicator showed black. The page colour goes there.
        .background(Theme.canvas.ignoresSafeArea())
        .environment(\.openInFamily) { go(to: $0, from: id, fromList: false) }
        // On the Mac a click in the sidebar changes `start`: glide when it's a
        // neighbour, just show it otherwise.
        .onChange(of: start) { old, new in go(to: new, from: current ?? old, fromList: true) }
    }

    private var transition: AnyTransition {
        if reduceMotion { return .opacity }
        let sign: CGFloat = from == .trailing ? 1 : -1
        return .asymmetric(
            insertion: .offset(x: sign * Self.travel).combined(with: .opacity),
            removal: .offset(x: -sign * Self.travel).combined(with: .opacity))
    }

    /// The boat, and the crew strip when there is a crew: above the conversation,
    /// and kept still while it changes.
    @ViewBuilder
    private func header(for id: String) -> some View {
        if let summary = connection.sessions.first(where: { $0.id == id }) {
            let crew = CrewGraph.build(for: id, in: connection.sessions,
                                       timelineFor: { connection.timeline(for: $0) })
            // The boat sails while anyone aboard works.
            let underWay = summary.status == .working
                || (crew.map { ([$0.lead] + $0.helpers).contains(where: \.isWorking) } ?? false)
            VStack(spacing: 0) {
                SailingStrip(working: underWay, session: summary.id)
                    .padding(.horizontal, Theme.Spacing.lg)
                    .frame(maxWidth: Theme.readingWidth)
                    .frame(maxWidth: .infinity)
                if let crew, crew.shouldShowStrip {
                    CrewStripView(graph: crew)
                }
            }
            .background(Theme.canvas)
        }
    }

    private func go(to target: String, from here: String, fromList: Bool) {
        guard target != here else { return }
        guard let edge = Self.neighbourEdge(from: here, to: target, in: connection.sessions,
                                            crewPosition: { a, b in
                                                guard let crew = CrewGraph.build(for: a, in: connection.sessions,
                                                                                 timelineFor: { connection.timeline(for: $0) }),
                                                      let pa = crew.position(of: a), let pb = crew.position(of: b) else { return nil }
                                                return (pa, pb)
                                            })
        else {
            if fromList { current = target } else { elsewhere(target) }
            return
        }
        // The edge first, on its own update, so the leaving view also glides the
        // new way (a view takes the transition it last had when it's removed).
        from = edge
        DispatchQueue.main.async {
            withAnimation(.smooth(duration: 0.3)) { current = target }
            if !fromList { onShow?(target) }
        }
    }

    /// Pure: the side a neighbour comes in from, or nil when `b` isn't one of
    /// `a`'s neighbours. The crew strip's order first; else agents in the same
    /// folder, older to the left.
    nonisolated static func neighbourEdge(from a: String, to b: String, in sessions: [SessionSummary],
                                          crewPosition: (String, String) -> (Int, Int)?) -> Edge? {
        if let (pa, pb) = crewPosition(a, b) { return edge(from: pa, to: pb) }
        guard let sa = sessions.first(where: { $0.id == a }), let sb = sessions.first(where: { $0.id == b }),
              let ca = sa.cwd, ca == sb.cwd else { return nil }
        return (sb.createdMs, sb.id) > (sa.createdMs, sa.id) ? .trailing : .leading
    }

    /// Pure: which side the next session comes in from, by strip positions.
    nonisolated static func edge(from a: Int, to b: Int) -> Edge { b > a ? .trailing : .leading }
}
