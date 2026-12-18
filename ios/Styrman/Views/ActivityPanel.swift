import SwiftUI

/// The status line while the agent works, as a button: tap it and what the agent is
/// doing opens under it, in place (its to-dos, its latest reasoning, the turn's steps);
/// tap again to close. Closed by default, nothing remembered.
///
/// The host draws the line (`label`); this adds the tap and the panel. It reads only
/// what the panel shows, and only while the panel is open.
struct ActivityExpander<Label: View, Row: View>: View {
    let timeline: SessionTimeline
    var cwd: String?
    var accessibilityLine: String
    @ViewBuilder let label: Label
    /// One step of the turn, as the host draws steps (`last`: no line below it).
    @ViewBuilder let row: (ToolItem, Bool) -> Row
    @State private var open = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Button { withAnimation(.snappy) { open.toggle() } } label: {
                label.contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(accessibilityLine)
            .accessibilityHint(open ? "Hides what it is doing" : "Shows what it is doing")
            .accessibilityAddTraits(.isButton)
            if open {
                ActivityPanel(activity: timeline.activity, timeline: timeline, row: row)
                    .transition(.opacity)
            }
        }
    }
}

/// The open panel: to-do list, latest reasoning, the turn's steps. A section with
/// nothing in it (no list, no or redacted reasoning, no steps yet) is left out.
struct ActivityPanel<Row: View>: View {
    let activity: WorkActivity
    let timeline: SessionTimeline
    @ViewBuilder let row: (ToolItem, Bool) -> Row

    var body: some View {
        let todos = activity.todos
        let thought = activity.thought
        let steps = timeline.turnTools()
        let show = Self.sections(todos: todos, thought: thought, stepCount: steps.count)
        VStack(alignment: .leading, spacing: 10) {
            if show.todos {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(Array(todos.enumerated()), id: \.offset) { _, t in
                        HStack(alignment: .firstTextBaseline, spacing: 8) {
                            Image(systemName: Self.symbol(t.status)).font(.caption)
                                .foregroundStyle(t.status == "in_progress" ? Color.primary : Color.secondary)
                                .frame(width: 16)
                            Text(t.content)
                                .font(.footnote)
                                .fontWeight(t.status == "in_progress" ? .medium : .regular)
                                .foregroundStyle(t.status == "completed" ? Color.secondary : Color.primary)
                                .strikethrough(t.status == "completed", color: .secondary)
                        }
                    }
                }
            }
            if show.thought, let thought {
                let code = Theme.selected.isCode
                ScrollView {
                    Text(thought)
                        .font(code ? .footnote.italic() : .footnote)
                        .foregroundStyle(code ? AnyShapeStyle(Theme.reasoning) : AnyShapeStyle(.secondary.opacity(0.85)))
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .textSelection(.enabled)
                }
                .frame(maxHeight: 96)
                .accessibilityLabel("Latest reasoning")
            }
            if show.steps {
                ScrollView {
                    VStack(spacing: 0) {
                        ForEach(steps, id: \.call) { t in
                            row(t, t.call == steps.last?.call)
                        }
                    }
                }
                .frame(maxHeight: 220)
            }
            if !show.todos && !show.thought && !show.steps {
                Text("Nothing to show yet.").font(.footnote).foregroundStyle(.secondary)
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.secondary.opacity(0.08), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
    }

    /// Which parts the panel has: a part with nothing in it (no list, no reasoning or
    /// only redacted, no steps yet) is left out, not drawn empty.
    nonisolated static func sections(todos: [PlanEntry], thought: String?, stepCount: Int)
        -> (todos: Bool, thought: Bool, steps: Bool) {
        (!todos.isEmpty,
         !(thought ?? "").trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
         stepCount > 0)
    }

    nonisolated static func symbol(_ status: String) -> String {
        switch status {
        case "completed": "checkmark.circle.fill"
        case "in_progress": "circle.inset.filled"
        default: "circle"
        }
    }
}
