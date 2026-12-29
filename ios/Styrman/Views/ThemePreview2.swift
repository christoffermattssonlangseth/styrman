// ThemePreview2: PROTOTYPE of the "Night Bridge" look (design/visual-refresh-lookfable.md).
//
// Previews only. Nothing in the app uses this file, and it uses nothing of the app's
// except the boat (SailingStrip) and the helm (WorkingHelm), which it shows unchanged.
// Its tokens (Look2) are a sketch of what would later become a column in Theme.Palette.
// Fake data throughout; no connection, no timelines.
// Not on Mac Catalyst: its deployment target is older than glass.

#if DEBUG && !targetEnvironment(macCatalyst)
import SwiftUI

// MARK: - Tokens

enum Look2 {
    private static func dyn(_ light: UInt32, _ dark: UInt32) -> Color {
        func ui(_ hex: UInt32) -> UIColor {
            UIColor(red: CGFloat((hex >> 16) & 0xFF) / 255, green: CGFloat((hex >> 8) & 0xFF) / 255,
                    blue: CGFloat(hex & 0xFF) / 255, alpha: 1)
        }
        return Color(UIColor { $0.userInterfaceStyle == .dark ? ui(dark) : ui(light) })
    }

    // Planes: told apart by tone, not by outlines. Light: chart paper. Dark: the bridge at night.
    static let canvas = dyn(0xF6F4EE, 0x070A0C)
    static let surface1 = dyn(0xFFFFFF, 0x151C20)   // cards, grouped rows
    static let surface2 = dyn(0xEEEBE2, 0x202A2F)   // controls on a card, own prompt
    static let surface3 = dyn(0xE4E0D4, 0x2C383E)   // pressed, selected
    static let well = dyn(0xEFECE3, 0x050708)       // code and commands: sunk below the card
    static let hairline = dyn(0xDDD9CC, 0x2C383E)

    static let text1 = dyn(0x10201C, 0xE8EEEC)
    static let text2 = dyn(0x54615D, 0x9AA8A5)
    static let text3 = dyn(0x7C8884, 0x7A8885)      // timestamps and counters only

    // One accent for what you can press. Meaning has its own colours.
    static let accent = dyn(0x08724A, 0x6FE3A8)     // starboard green
    static let onAccent = dyn(0xFFFFFF, 0x06130D)
    static let success = dyn(0x15722F, 0x4CB782)    // done, added lines: quieter than the accent
    static let attention = dyn(0x8F5400, 0xF2B84B)  // needs you
    static let error = dyn(0xB92B2B, 0xFF6B6B)      // port red: deny, failed, removed
    static let reasoning = dyn(0x3F6272, 0x8FB0C2)

    enum Radius {
        static let chip: CGFloat = 8
        static let control: CGFloat = 12
        static let card: CGFloat = 20
        static let float: CGFloat = 26   // composer, pinned approval, sheets
    }

    enum Space {
        static let xxs: CGFloat = 2
        static let xs: CGFloat = 4
        static let sm: CGFloat = 8
        static let md: CGFloat = 12
        static let lg: CGFloat = 16
        static let xl: CGFloat = 24
        static let xxl: CGFloat = 32
    }

    enum Motion {
        static let quick = Animation.snappy(duration: 0.2)                 // a state changed
        static let settle = Animation.spring(response: 0.35, dampingFraction: 0.86) // layout moved
        static let arrive = Animation.bouncy(duration: 0.4, extraBounce: 0.1)       // an approval came in
    }

    /// Two voices. `mono: true` keeps today's monospaced interface (one step down, as the
    /// Code theme does on the phone); `false` sets the app's own words in SF Pro and
    /// leaves monospace to what the machine said (`code`).
    struct TypeScale {
        var mono = true
        private func f(_ style: Font.TextStyle, _ weight: Font.Weight = .regular) -> Font {
            .system(style, design: mono ? .monospaced : .default, weight: weight)
        }
        var screenTitle: Font { f(mono ? .title2 : .largeTitle, .bold) }
        var sectionTitle: Font { f(.subheadline, .semibold) }
        var rowTitle: Font { f(mono ? .callout : .body, .semibold) }
        var body: Font { f(mono ? .callout : .body) }
        var button: Font { f(.callout, .semibold) }
        var meta: Font { f(mono ? .caption : .footnote) }
        var micro: Font { f(.caption2, .medium) }
        var code: Font { .system(.footnote, design: .monospaced) }
    }
}

private struct Look2TypeKey: EnvironmentKey {
    static let defaultValue = Look2.TypeScale()
}

extension EnvironmentValues {
    var look2Type: Look2.TypeScale {
        get { self[Look2TypeKey.self] }
        set { self[Look2TypeKey.self] = newValue }
    }
}

// MARK: - Modifiers

extension View {
    /// Plane 1, content: a tonal card. No border in the dark; a hairline on paper.
    func look2Card(tint: Color? = nil, radius: CGFloat = Look2.Radius.card) -> some View {
        modifier(Look2Card(tint: tint, radius: radius))
    }

    /// Plane 2, controls that float over content: Liquid Glass. Never for rows.
    func look2Floating(tint: Color? = nil, radius: CGFloat = Look2.Radius.float) -> some View {
        glassEffect(tint.map { .regular.tint($0.opacity(0.12)) } ?? .regular, in: .rect(cornerRadius: radius))
    }

    /// Code and commands sit in a well, below the card they are on.
    func look2Well() -> some View {
        padding(Look2.Space.md)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Look2.well, in: .rect(cornerRadius: Look2.Radius.control))
    }
}

private struct Look2Card: ViewModifier {
    let tint: Color?
    let radius: CGFloat
    @Environment(\.colorScheme) private var scheme

    func body(content: Content) -> some View {
        let shape = RoundedRectangle(cornerRadius: radius, style: .continuous)
        let fill = tint.map { Look2.surface1.mix(with: $0, by: scheme == .dark ? 0.10 : 0.06) } ?? Look2.surface1
        content
            .background(fill, in: shape)
            .overlay { if scheme == .light { shape.strokeBorder(Look2.hairline, lineWidth: 1) } }
    }
}

struct Look2ButtonStyle: ButtonStyle {
    enum Kind { case allow, deny, plain }
    var kind = Kind.plain
    @Environment(\.look2Type) private var type

    func makeBody(configuration: Configuration) -> some View {
        let shape = RoundedRectangle(cornerRadius: Look2.Radius.control + 2, style: .continuous)
        configuration.label
            .font(type.button)
            .foregroundStyle(kind == .allow ? Look2.onAccent : kind == .deny ? Look2.error : Look2.text1)
            .frame(maxWidth: .infinity, minHeight: 48)
            .background(kind == .allow ? Look2.accent : kind == .deny ? Look2.error.opacity(0.14) : Look2.surface2,
                        in: shape)
            .contentShape(shape)
            .scaleEffect(configuration.isPressed ? 0.97 : 1)
            .opacity(configuration.isPressed ? 0.85 : 1)
            .animation(Look2.Motion.quick, value: configuration.isPressed)
    }
}

// MARK: - Fake data

private enum P2Agent {
    case claude, codex, agy

    var color: Color {
        switch self {
        case .claude: Color(red: 1.0, green: 0.62, blue: 0.42)
        case .codex: Color(red: 0.30, green: 0.78, blue: 0.60)
        case .agy: Color(red: 0.48, green: 0.65, blue: 1.0)
        }
    }

    var symbol: String {
        switch self {
        case .claude: "asterisk"
        case .codex: "chevron.left.forwardslash.chevron.right"
        case .agy: "atom"
        }
    }
}

private enum P2Status { case working, needsYou, answered, failed, done }

// MARK: - Parts

private struct P2Avatar: View {
    let agent: P2Agent
    var size: CGFloat = 40

    var body: some View {
        Image(systemName: agent.symbol)
            .font(.system(size: size * 0.42, weight: .semibold))
            .foregroundStyle(agent.color)
            .frame(width: size, height: size)
            .background(agent.color.opacity(0.16), in: .rect(cornerRadius: size * 0.3))
    }
}

/// The status as one line of words. Only "needs you" and "failed" get colour; the rest stay quiet.
private struct P2StatusLine: View {
    let status: P2Status
    let detail: String
    let tint: Color
    @Environment(\.look2Type) private var type

    var body: some View {
        HStack(spacing: 6) {
            switch status {
            case .working: WorkingHelm(color: tint).frame(width: 14, height: 14)
            case .needsYou: Image(systemName: "hand.raised.fill").foregroundStyle(Look2.attention)
            case .failed: Image(systemName: "exclamationmark.circle.fill").foregroundStyle(Look2.error)
            case .done: Image(systemName: "checkmark").foregroundStyle(Look2.success)
            case .answered: EmptyView()
            }
            Text(detail)
                .foregroundStyle(status == .needsYou ? Look2.attention : status == .failed ? Look2.error : Look2.text2)
                .lineLimit(1)
        }
        .font(type.meta)
        .imageScale(.small)
    }
}

private struct P2SessionRow: View {
    let agent: P2Agent
    let title: String
    let status: P2Status
    let detail: String
    let time: String
    @Environment(\.look2Type) private var type

    var body: some View {
        HStack(spacing: Look2.Space.md) {
            P2Avatar(agent: agent)
            VStack(alignment: .leading, spacing: Look2.Space.xs) {
                Text(title).font(type.rowTitle)
                    .foregroundStyle(status == .done ? Look2.text2 : Look2.text1).lineLimit(1)
                P2StatusLine(status: status, detail: detail, tint: agent.color)
            }
            Spacer(minLength: Look2.Space.sm)
            Text(time).font(type.micro).monospacedDigit().foregroundStyle(Look2.text3)
        }
        .padding(.horizontal, Look2.Space.lg).padding(.vertical, Look2.Space.md)
        .frame(minHeight: 64)
    }
}

/// Rows of one section share a block; a divider inset to the text keeps them apart.
private struct P2Block<Content: View>: View {
    let title: String
    let count: Int
    var tint: Color? = nil
    @ViewBuilder var content: Content
    @Environment(\.look2Type) private var type

    var body: some View {
        VStack(alignment: .leading, spacing: Look2.Space.sm) {
            HStack(spacing: 6) {
                Text(title).foregroundStyle(tint ?? Look2.text2)
                Text("\(count)").monospacedDigit().foregroundStyle(Look2.text3)
            }
            .font(type.sectionTitle)
            .padding(.leading, Look2.Space.xs)
            VStack(spacing: 0) { content }.look2Card(tint: tint)
        }
    }
}

private struct P2Divider: View {
    var body: some View {
        Rectangle().fill(Look2.hairline).frame(height: 1).padding(.leading, 68)
    }
}

// MARK: - 1. Session list

private struct P2SessionList: View {
    @Environment(\.look2Type) private var type

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Look2.Space.xl) {
                VStack(alignment: .leading, spacing: Look2.Space.xs) {
                    Text("Styrman").font(type.screenTitle).foregroundStyle(Look2.text1)
                    HStack(spacing: 6) {
                        Circle().fill(Look2.success).frame(width: 7, height: 7)
                        Text("mac-studio").font(type.meta).foregroundStyle(Look2.text2)
                    }
                }
                P2Block(title: "Needs you", count: 1, tint: Look2.attention) {
                    P2SessionRow(agent: .claude, title: "mail: caller check", status: .needsYou,
                                 detail: "Allow: cargo install --locked", time: "2m")
                }
                P2Block(title: "Under way", count: 2) {
                    P2SessionRow(agent: .codex, title: "jobcap", status: .working,
                                 detail: "Tacking · running the tests", time: "now")
                    P2Divider()
                    P2SessionRow(agent: .agy, title: "night stats", status: .working,
                                 detail: "Reading night_stats.rs", time: "now")
                }
                P2Block(title: "Earlier", count: 2) {
                    P2SessionRow(agent: .claude, title: "biglag", status: .answered, detail: "Answered", time: "14:02")
                    P2Divider()
                    P2SessionRow(agent: .codex, title: "slack docs", status: .done, detail: "Done, checked", time: "11:40")
                }
            }
            .padding(Look2.Space.lg)
        }
        .background(Look2.canvas)
    }
}

// MARK: - 2. Conversation (with 4. the composer)

private struct P2Reasoning: View {
    @State private var expanded = false
    @Environment(\.look2Type) private var type

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button { withAnimation(Look2.Motion.settle) { expanded.toggle() } } label: {
                HStack(spacing: 6) {
                    Image(systemName: "chevron.right").imageScale(.small)
                        .rotationEffect(.degrees(expanded ? 90 : 0)).frame(width: 16)
                    Text("Reasoning · 3 notes").lineLimit(1).layoutPriority(1)
                    if !expanded { Text("The cap check reads the wrong clock").lineLimit(1).opacity(0.75) }
                }
                .frame(maxWidth: .infinity, minHeight: 28, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            if expanded {
                Text("The cap check reads the wrong clock.\n\nRuns are stamped with now_ms(), the scheduler passes its own now.\n\nUse the scheduler's.")
                    .padding(.leading, Look2.Space.md)
                    .overlay(alignment: .leading) { Capsule().fill(Look2.reasoning.opacity(0.4)).frame(width: 2) }
            }
        }
        .font(type.mono ? type.meta.italic() : type.meta)
        .foregroundStyle(Look2.reasoning)
    }
}

private struct P2ToolRun: View {
    @Environment(\.look2Type) private var type

    private func line(_ symbol: String, _ text: String, ok: Bool = true) -> some View {
        HStack(spacing: Look2.Space.sm) {
            Image(systemName: symbol).foregroundStyle(Look2.text2).frame(width: 18)
            Text(text).font(type.code).foregroundStyle(Look2.text1).lineLimit(1)
            Spacer(minLength: Look2.Space.xs)
            Image(systemName: ok ? "checkmark" : "xmark").fontWeight(.bold)
                .foregroundStyle(ok ? Look2.success : Look2.error)
        }
        .imageScale(.small)
        .padding(.horizontal, Look2.Space.md).frame(minHeight: 36)
    }

    var body: some View {
        VStack(spacing: 0) {
            line("doc.text", "read crates/styrd/src/jobs.rs")
            line("pencil", "edit crates/styrd/src/jobs.rs  +6 −2")
            line("terminal", "$ cargo test -q -p styrd cap", ok: false)
        }
        .look2Card(radius: Look2.Radius.control + 2)
    }
}

private struct P2Composer: View {
    @Environment(\.look2Type) private var type

    var body: some View {
        VStack(alignment: .leading, spacing: Look2.Space.sm) {
            Text("Message Codex").font(type.body).foregroundStyle(Look2.text3)
                .padding(.horizontal, Look2.Space.sm).padding(.top, Look2.Space.xs)
            HStack(spacing: Look2.Space.xs) {
                Image(systemName: "plus").frame(width: 44, height: 44)
                Text("gpt-5 · medium").font(type.micro).foregroundStyle(Look2.text2)
                    .padding(.horizontal, Look2.Space.sm).padding(.vertical, 6)
                    .background(Look2.surface2, in: Capsule())
                Spacer()
                Image(systemName: "mic").frame(width: 44, height: 44)
                Image(systemName: "arrow.up").fontWeight(.bold)
                    .foregroundStyle(Look2.onAccent)
                    .frame(width: 36, height: 36)
                    .background(Look2.accent, in: Circle())
                    .frame(width: 44, height: 44)
            }
            .foregroundStyle(Look2.text2)
        }
        .padding(Look2.Space.sm)
        .look2Floating()
        .padding(.horizontal, Look2.Space.md).padding(.bottom, Look2.Space.sm)
    }
}

private struct P2Conversation: View {
    @Environment(\.look2Type) private var type

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Look2.Space.lg) {
                HStack(spacing: Look2.Space.sm) {
                    Rectangle().fill(Look2.hairline).frame(height: 1)
                    Text("14:02").font(type.micro).monospacedDigit().foregroundStyle(Look2.text3)
                }
                Text("Why does the job cap let a fourth run start?")
                    .font(type.body).foregroundStyle(Look2.text1)
                    .padding(.horizontal, 14).padding(.vertical, 10)
                    .background(Look2.surface2, in: .rect(cornerRadius: Look2.Radius.card))
                    .frame(maxWidth: .infinity, alignment: .trailing)
                    .padding(.leading, 48)
                P2Reasoning()
                P2ToolRun()
                Text("The cap compared against the wall clock, while runs were stamped by the scheduler. One line fixes it:")
                    .font(type.body).foregroundStyle(Look2.text1).lineSpacing(3)
                Text("let running = runs.active_at(now);")
                    .font(type.code).foregroundStyle(Look2.text1)
                    .look2Well()
            }
            .padding(Look2.Space.lg)
        }
        .background(Look2.canvas)
        // The boat, unchanged, under the header: its water is the header's edge.
        .safeAreaInset(edge: .top, spacing: 0) {
            SailingStrip(working: true).allowsHitTesting(false).padding(.horizontal, Look2.Space.lg)
        }
        .safeAreaInset(edge: .bottom, spacing: 0) { P2Composer() }
    }
}

// MARK: - 3. Approval card

private struct P2Approval: View {
    @Environment(\.look2Type) private var type

    var body: some View {
        VStack(alignment: .leading, spacing: Look2.Space.md) {
            HStack(spacing: Look2.Space.sm) {
                Image(systemName: "hand.raised.fill").foregroundStyle(Look2.attention)
                Text("Allow this?").font(type.rowTitle).foregroundStyle(Look2.text1)
                Spacer()
                Text("4:32").font(type.meta).monospacedDigit().foregroundStyle(Look2.text2)
                    .contentTransition(.numericText(countsDown: true))
            }
            Text("Run the release script").font(type.meta).foregroundStyle(Look2.text2)
            Text("$ scripts/release --tag v2.4.0 --push")
                .font(type.code).foregroundStyle(Look2.text1)
                .look2Well()
            HStack(spacing: Look2.Space.sm) {
                Button("Deny") {}.buttonStyle(Look2ButtonStyle(kind: .deny))
                Button("Allow") {}.buttonStyle(Look2ButtonStyle(kind: .allow))
            }
            Button {} label: { Label("Always for this repo", systemImage: "checkmark.shield") }
                .buttonStyle(Look2ButtonStyle())
        }
        .padding(Look2.Space.lg)
        .look2Floating(tint: Look2.attention)
        .padding(Look2.Space.md)
    }
}

// MARK: - 5. Inbox

private struct P2InboxCard: View {
    let agent: P2Agent
    let title: String
    let eyebrow: String
    let text: String
    var command: String? = nil
    @Environment(\.look2Type) private var type

    var body: some View {
        VStack(alignment: .leading, spacing: Look2.Space.md) {
            Label(eyebrow, systemImage: command != nil ? "hand.raised.fill" : "text.bubble")
                .font(type.micro).foregroundStyle(command != nil ? Look2.attention : Look2.text2)
            HStack(spacing: Look2.Space.md) {
                P2Avatar(agent: agent)
                VStack(alignment: .leading, spacing: Look2.Space.xxs) {
                    Text(title).font(type.rowTitle).foregroundStyle(Look2.text1).lineLimit(1)
                    Text(text).font(type.meta).foregroundStyle(Look2.text2).lineLimit(2)
                }
            }
            if let command {
                Text(command).font(type.code).foregroundStyle(Look2.text1).look2Well()
                HStack(spacing: Look2.Space.sm) {
                    Button("Deny") {}.buttonStyle(Look2ButtonStyle(kind: .deny))
                    Button("Allow") {}.buttonStyle(Look2ButtonStyle(kind: .allow))
                }
            }
        }
        .padding(Look2.Space.lg)
        .frame(maxWidth: .infinity, alignment: .leading)
        .look2Card(tint: command != nil ? Look2.attention : nil)
    }
}

private struct P2Inbox: View {
    @Environment(\.look2Type) private var type

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Look2.Space.md) {
                Text("Inbox").font(type.screenTitle).foregroundStyle(Look2.text1)
                    .padding(.bottom, Look2.Space.sm)
                P2InboxCard(agent: .claude, title: "mail: caller check", eyebrow: "Needs approval · 2 min",
                            text: "Install the staged daemon build", command: "$ cargo install --locked --root stage")
                P2InboxCard(agent: .codex, title: "jobcap", eyebrow: "Answered · 14:02",
                            text: "The cap now uses the scheduler's clock. Three tests updated.")
            }
            .padding(Look2.Space.lg)
        }
        .background(Look2.canvas)
        .overlay(alignment: .bottom) {
            HStack(spacing: Look2.Space.md) {
                Text("Marked biglag done").font(type.meta).foregroundStyle(Look2.text1)
                Text("Undo").font(type.button).foregroundStyle(Look2.accent)
            }
            .padding(.horizontal, Look2.Space.lg).frame(minHeight: 44)
            .glassEffect(.regular.interactive(), in: .capsule)
            .padding(.bottom, Look2.Space.lg)
        }
    }
}

// MARK: - Previews

#Preview("1 List · dark · mono kept") {
    P2SessionList().preferredColorScheme(.dark)
}

#Preview("1 List · dark · system font") {
    P2SessionList().environment(\.look2Type, .init(mono: false)).preferredColorScheme(.dark)
}

#Preview("1 List · light") {
    P2SessionList().preferredColorScheme(.light)
}

#Preview("2+4 Conversation and composer · dark") {
    P2Conversation().preferredColorScheme(.dark)
}

#Preview("2+4 Conversation · system font") {
    P2Conversation().environment(\.look2Type, .init(mono: false)).preferredColorScheme(.dark)
}

#Preview("2+4 Conversation · light") {
    P2Conversation().preferredColorScheme(.light)
}

#Preview("3 Approval · dark") {
    ZStack(alignment: .bottom) { P2Conversation(); P2Approval().padding(.bottom, 110) }
        .preferredColorScheme(.dark)
}

#Preview("3 Approval · light") {
    ZStack(alignment: .bottom) { Look2.canvas.ignoresSafeArea(); P2Approval() }
        .preferredColorScheme(.light)
}

#Preview("5 Inbox · dark") {
    P2Inbox().preferredColorScheme(.dark)
}

#Preview("5 Inbox · light · system font") {
    P2Inbox().environment(\.look2Type, .init(mono: false)).preferredColorScheme(.light)
}
#endif
