import SwiftUI

/// The working line on the Mac: what the agent is doing (its step, its reasoning, its
/// to-dos), or the agent's own words when nothing more is known. Tap for the details.
/// A view of its own, so activity updates don't redraw the conversation around it.
struct MacActivityLine: View {
    let timeline: SessionTimeline
    let cwd: String?
    /// The agent's own status word, when styrd has one.
    let fallback: String?

    var body: some View {
        let a = timeline.activity
        let line = ActivityText.line(todos: a.todos, stepTool: a.stepTool, thought: a.thought,
                                     thoughtIsLatest: a.thoughtIsLatest, cwd: cwd)
        let working = line ?? (fallback?.isEmpty == false ? fallback! : "Working…")
        ActivityExpander(timeline: timeline, cwd: cwd, accessibilityLine: "Working: \(working)") {
            Text(working)
                .font(.callout)
                .foregroundStyle(.secondary)
                .lineLimit(line == nil ? nil : 1)
                .truncationMode(.tail)
                .frame(maxWidth: .infinity, alignment: .leading)
        } row: { item, _ in
            Text(ActivityText.step(item.tool, cwd: cwd))
                .font(.footnote)
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.vertical, 2)
        }
    }
}
