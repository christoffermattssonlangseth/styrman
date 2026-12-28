// The watch face complication: how many things need you, from the watch app's
// latest list (the app reloads it whenever the phone sends one).

import SwiftUI
import WidgetKit

struct NeedsYouEntry: TimelineEntry {
    let date: Date
    /// nil until the watch app has heard from the phone once.
    let count: Int?
}

struct NeedsYouProvider: TimelineProvider {
    func placeholder(in context: Context) -> NeedsYouEntry { NeedsYouEntry(date: .now, count: 1) }

    func getSnapshot(in context: Context, completion: @escaping (NeedsYouEntry) -> Void) {
        completion(NeedsYouEntry(date: .now, count: context.isPreview ? 1 : WatchCount.load()?.count))
    }

    func getTimeline(in context: Context, completion: @escaping (Timeline<NeedsYouEntry>) -> Void) {
        completion(Timeline(entries: [NeedsYouEntry(date: .now, count: WatchCount.load()?.count)], policy: .never))
    }
}

struct NeedsYouView: View {
    @Environment(\.widgetFamily) private var family
    let entry: NeedsYouEntry

    private var count: String { entry.count.map(String.init) ?? "–" }
    private var symbol: String { (entry.count ?? 0) > 0 ? "hand.raised.fill" : "checkmark" }
    private var phrase: String {
        switch entry.count {
        case nil: "Styrman"
        case 0?: "Nothing needs you"
        case 1?: "1 needs you"
        case let n?: "\(n) need you"
        }
    }

    var body: some View {
        switch family {
        case .accessoryInline:
            Label(phrase, systemImage: symbol)
        case .accessoryRectangular:
            VStack(alignment: .leading) {
                Text("Styrman").font(.headline).widgetAccentable()
                Label(phrase, systemImage: symbol)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        case .accessoryCorner:
            Image(systemName: symbol)
                .widgetLabel(phrase)
        default:
            ZStack {
                AccessoryWidgetBackground()
                VStack(spacing: 0) {
                    Image(systemName: symbol).font(.caption2)
                    Text(count).font(.title3.weight(.semibold)).widgetAccentable()
                }
            }
        }
    }
}

@main
struct NeedsYouComplication: Widget {
    var body: some WidgetConfiguration {
        StaticConfiguration(kind: WatchCount.widgetKind, provider: NeedsYouProvider()) { entry in
            NeedsYouView(entry: entry)
                .containerBackground(for: .widget) { Color.clear }
                .accessibilityLabel(entry.count == nil ? "Styrman" : "Styrman: \(entry.count ?? 0) need you")
        }
        .configurationDisplayName("Needs you")
        .description("How many approvals, questions and sessions are waiting for you.")
        .supportedFamilies([.accessoryCircular, .accessoryCorner, .accessoryInline, .accessoryRectangular])
    }
}
