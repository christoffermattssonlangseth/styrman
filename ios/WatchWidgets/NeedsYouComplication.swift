// The watch face complication: how many things need you, from the watch app's
// latest list (the app reloads it whenever the phone sends one).

import SwiftUI
import WidgetKit

struct NeedsYouEntry: TimelineEntry {
    let date: Date
    /// nil until the watch app has heard from the phone once.
    let count: Int?
    /// Not checked lately, or a Mac couldn't be reached: a zero then isn't a real zero.
    var doubtful = false
    var at: Date?
}

struct NeedsYouProvider: TimelineProvider {
    func placeholder(in context: Context) -> NeedsYouEntry { NeedsYouEntry(date: .now, count: 1) }

    func getSnapshot(in context: Context, completion: @escaping (NeedsYouEntry) -> Void) {
        completion(context.isPreview ? NeedsYouEntry(date: .now, count: 1) : Self.entries().first!)
    }

    func getTimeline(in context: Context, completion: @escaping (Timeline<NeedsYouEntry>) -> Void) {
        // The watch app reloads it with each list; it turns doubtful on its own once old.
        completion(Timeline(entries: Self.entries(), policy: .never))
    }

    static func entries(now: Date = .now) -> [NeedsYouEntry] {
        guard let face = WatchCount.load() else { return [NeedsYouEntry(date: now, count: nil)] }
        let stale = face.at.addingTimeInterval(WatchCount.staleAfter)
        let first = NeedsYouEntry(date: now, count: face.count, doubtful: face.partial || stale <= now, at: face.at)
        guard stale > now else { return [first] }
        return [first, NeedsYouEntry(date: stale, count: face.count, doubtful: true, at: face.at)]
    }
}

struct NeedsYouView: View {
    @Environment(\.widgetFamily) private var family
    let entry: NeedsYouEntry

    /// A zero it can't vouch for is shown as unknown.
    private var unknown: Bool { entry.count == nil || (entry.doubtful && entry.count == 0) }
    private var count: String { unknown ? "–" : String(entry.count ?? 0) }
    private var symbol: String { (entry.count ?? 0) > 0 ? "hand.raised.fill" : unknown ? "questionmark" : "checkmark" }
    private var phrase: String {
        let since = entry.at.map { " · \($0.formatted(date: .omitted, time: .shortened))" } ?? ""
        switch entry.count {
        case nil: return "Styrman"
        case 0? where entry.doubtful: return "Not sure" + since
        case 0?: return "Nothing needs you"
        case 1?: return "1 needs you" + (entry.doubtful ? since : "")
        case let n?: return "\(n) need you" + (entry.doubtful ? since : "")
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
                .accessibilityLabel(entry.count == nil || (entry.doubtful && entry.count == 0)
                    ? "Styrman: not sure what needs you" : "Styrman: \(entry.count ?? 0) need you")
        }
        .configurationDisplayName("Needs you")
        .description("How many approvals, questions and sessions are waiting for you.")
        .supportedFamilies([.accessoryCircular, .accessoryCorner, .accessoryInline, .accessoryRectangular])
    }
}
