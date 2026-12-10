import SwiftUI

struct UsageStartRow: View {
    let start: UsageStart
    let decide: (UsageStartChoice) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            Label(start.title, systemImage: start.state.pending ? "clock" : "arrow.triangle.swap")
                .font(.subheadline.weight(.semibold))
            Text(start.status).font(.caption)
            Text(start.note ?? start.reason).font(.caption).foregroundStyle(.secondary)
            if start.state.pending {
                Menu("Actions") {
                    if start.state == .asking {
                        ForEach([UsageStartChoice.wait, .substitute], id: \.self) { choice in
                            if let label = start.title(for: choice) {
                                Button(label) { decide(choice) }
                            }
                        }
                    }
                    Button("Cancel", role: .destructive) { decide(.cancel) }
                }
                .font(.caption)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}
