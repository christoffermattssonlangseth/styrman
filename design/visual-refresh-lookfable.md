# Visual refresh proposal: "Night Bridge"

Status: approved and built behind Settings > Look (Classic / Night Bridge / Harbour, default Classic).
The text below is the proposal as written; where the build differs, this list says so.

- The switch is `AppLook` (key `appLook`). A look is one `LookTokens` value: `Theme.NightBridge.tokens`,
  and `Theme.Harbour.tokens` (nil until it is designed, which draws as Classic). Views ask `Theme`, never a look by name.
- Not built: the interface-font choice (step 9, left out on purpose), the type roles (they change sizes, so
  they belong with the font decision), and the "Appearance: Dark / System" setting (step 8: it needs a second
  new key). Code stays always dark; Night Bridge's light palette shows with the Standard theme.
- The message box and the pinned approval are glass, but the bands behind them stay opaque: the conversation
  does not yet pass under them. That needs eyes on a device.
- No new wording: the Inbox card has no added "Needs approval" line; the tint says it.
- The countdown does not roll, the reasoning row keeps its height and opens without a spring (inline
  animation in the conversation has lost the scroll position before). It gains only the thin rule beside its notes.
- Code blocks sit on `surface1` and inline code on `surface2`; `well` is used for the command inside an approval card.
- `ios/Styrman/Views/ThemePreview2.swift` (previews, used by nothing) is kept for the font decision.

The parts left out above, and the five suggestions at the end, are now each a switch under Settings > Try
(`LookExperimentsSection` in `Theme.swift`). All are off by default, work with every look and do nothing while off:
Interface font (Mono / System for names / System), Appearance (Dark / System, for the Code theme), Conversation
under the message box, Type roles, the Inbox's "Needs approval" line, Live countdown, Spring on the reasoning row,
No brackets on buttons, Boat's water in the accent colour, Theme colours for warnings and results, Accent, and
Fixed-size text follows the text size.

Line numbers refer to commit `bed3a5c9`. Paths are under `ios/Styrman/Views/` unless they say otherwise.

## Summary

- **What stays, whatever is chosen:** the boat (strip under the header and the three empty states), the helm, the
  reasoning row (one collapsed row per turn), every feature, every setting and its default, and the monospaced
  font for anyone who does not ask for a change.
- **What changes under one new switch, Look: Classic / Night Bridge (default Classic):** colour, depth, corner
  radii, spacing, button and card shapes, and motion. Classic is today's app, pixel for pixel.
- **The one font suggestion** is separate, opt-in and last: set the app's own words (titles, buttons, labels) in
  SF Pro and keep monospace for what the machine said. See [Type](#type). If it is never turned on, nothing about the font changes.
- **Biggest single gain for the least risk:** steps 1 to 3 of the rollout touch only `Theme.swift` and a handful
  of floating controls, and already give the new colours, depth and shapes on every screen.

## 1. Diagnosis: what dates the look today

The app has two themes, Standard (warm paper, light and dark) and Code (dark, green, monospaced). Most of the
points below are about Code, which is the dark terminal look; where Standard shares the problem it says so.

**1. Everything sits on one plane, held apart by outlines.**
In Code, five different surfaces have the same colour: `surface`, `bubble`, `codeFill`, `codeBlockFill` are all
`0x151B18` (`Theme.swift:191-198`), against a canvas of `0x0D1110` (contrast between the two: 1.1 to 1). A card
cannot be told from a code block, or a prompt bubble from the card it sits on, so each gets a 1 pt border instead
(`StyrmanCardModifier`, `Theme.swift:332-357`; `codeOutline`, `:370-381`; `rowBlock`,
`SessionListView.swift:1821-1845`). The file already notes the result: "softened so the screen reads less boxy"
(`Theme.swift:242-243`). Current iOS and macOS separate layers by tone and material, and keep lines for dividers.

**2. The platform's material is not used, and in one place it is turned off.**
The app targets iOS 26 (`ios/project.yml:5`) but has no `glassEffect` anywhere. Floating controls use the older
`.regularMaterial` and `.thinMaterial` capsules in about 15 places (for example `SessionDetailView.swift:213`,
`:269`, `:541`; `Inbox.swift:143`). The session list sets a solid bar on purpose
(`SessionListView.swift:449-452`), and the composer is an opaque box on an opaque band
(`SessionDetailView.swift:3135-3143`), so the conversation ends at a hard edge instead of passing under the controls.

**3. Thirteen corner radii, none related to each other.**
Standard has three tokens, 10, 18 and 20 (`Theme.swift:156-165`); Code flattens every one of them to 6
(`Theme.swift:29`). Beside the tokens there are about 95 literal radii in the views: 8 (23 times), 6 (21), 10 (17),
12 (11), 14 (10), and 2, 4, 5, 7, 9, 11, 16, 20. Nested shapes are not concentric: a 10 pt well inside an 18 pt
card with 12 pt padding (`SessionDetailView.swift:1913`), an 8 pt tool row with no `.continuous` style
(`:1725-1726`).

**4. Type hierarchy is squeezed into the smallest sizes.**
Counting `.font(...)` calls in the views: caption 397, footnote 255, subheadline 152, caption2 139, against body 24
and all titles together 36. Rows are told apart by weight and colour at 11 to 13 pt, not by size. There are also
about 30 fixed point sizes (`.system(size: 10)`, 9, 11, …) that ignore Dynamic Type. In Code, one modifier makes
every piece of text monospaced (`TerminalLook.swift:83`) and the phone steps it one size down to fit
(`Theme.swift:50-61`). When the title, the button and the shell command all use the same face, monospace no
longer says "this came from the machine".

**5. One green means five things.**
In Code, `live`, `diffAdded`, `solid` and `accent` are all `0x7EE787`, and `error` and `diffRemoved` are both
`0xFF7B72` (`Theme.swift:200-208`). So the send button, an added line, a connected Mac and a working agent share
one colour. The values are GitHub's dark palette (`7EE787`, `FF7B72`, `E3B341`, `E6EDF3`), which is why the app
looks like a familiar code host and not like itself.

**6. Colours bypass the theme.**
Raw system colours are used for meaning: `.green`/`.orange`/`.gray` for the connection dot
(`SessionListView.swift:1799`), `.green`/`.red` for a tool's result (`SessionDetailView.swift:1737-1738`),
`.orange` for warnings (`:2254`, `:3641`, `:3773`, `:4535`, `LeadRowView.swift:100`), a fixed purple for keywords
(`SyntaxColor.swift:88`), fixed shell colours (`SessionDetailView.swift:2468-2469`). Tints use about 15 different
opacities (0.08, 0.10, 0.12, 0.14, 0.16, 0.20, 0.22, …).

**7. Spacing has tokens that the views rarely use.**
`Theme.Spacing` is 4, 8, 12, 16 (`Theme.swift:167-172`). The most common padding in the views is the literal 10
(73 times), then 4, 8, 12, 2, 6 (48), 14 (23), with 3, 5, 7, 9 and 11 also present. Nothing is larger than 16, so
groups are as close together as the rows inside them and a screen reads as one even texture.

**8. Pills everywhere, all the same weight.**
Status (`StatusChip`, `Theme.swift:533-558`; `SessionStatusPill`, `SessionListView.swift:1935-2019`), machine tag
(`:2121-2129`), worker tag (`:2166-2174`), helper toggle (`:2068`), stage chip (`WorkStrip.swift:321-334`) and
agent badge (`Theme.swift:644-656`) are each a small tinted capsule at caption size. "Working" gets a filled pill
of the same weight as "Needs approval", so the one state that needs the eye does not stand out.

**9. Touch targets and affordance.**
The composer's buttons are 34 × 34 and 32 × 32 pt (`SessionDetailView.swift:2821`, `:2891`, `:2907`), under the
44 pt guideline. In the terminal style, Allow and Deny are plain text, `[y] approve`, with `.buttonStyle(.plain)`
(`:1825-1835`): the most important action in the app is the hardest to recognise as a button. The 3 pt coloured
bar on the leading edge of a card (`Theme.swift:347-351`) is a pattern from about 2019.

**10. Motion is one token plus ad hoc curves.**
`Theme.Motion` has only `snappy` (`Theme.swift:174-176`); elsewhere `easeOut(0.2)` and `easeOut(0.3)` are written
inline (`SessionListView.swift:1802`, `SessionDetailView.swift:549-551`, `:1597`). Symbol effects appear in five
files. Counters and timers jump instead of rolling (`:1890-1892`).

What is **not** dated and should be kept as the app's signature: the boat and its water, the helm that swings
while an agent works, the nautical words ("Tacking"), agent colours, the terminal conversation style, and the
restraint (no gradients, no drop shadows on content).

## 2. Direction: Night Bridge

The picture: a ship's bridge at night. A dark room, instruments that glow only as much as they need to, a red
light to port and a green one to starboard. In daylight the same room is a chart table: warm paper and ink.

Three rules carry the whole look:

1. **Tone, not lines.** Layers differ in brightness. Lines are for dividing rows inside a layer.
2. **Glass floats, content does not.** Anything that hovers over the conversation (composer, pinned approval,
   toolbars, toasts) is Liquid Glass. Rows, cards and messages never are.
3. **Colour is for meaning.** One accent for "you can press this". Amber only for "needs you". Everything else is quiet.

### Taken from current iOS and macOS

| From the platform | Used for |
|---|---|
| Liquid Glass (`glassEffect`, `GlassEffectContainer`, iOS 26 / macOS 26) | composer, pinned approval card, jump-to-latest, undo toast, banners |
| Scroll edge effect (`scrollEdgeEffectStyle`) | content fades under the header and the composer instead of a solid bar |
| Concentric, continuous corners; capsules for single-line controls | the four radius tokens below |
| Large titles that collapse into the bar | "Styrman", "Inbox" |
| Hierarchical SF Symbols and symbol effects (`.replace`, `.bounce`, `.breathe`) | status and action icons |
| `contentTransition(.numericText())` | countdowns, counts, costs |
| Spring animations as the default (`.snappy`, `.smooth`, `.bouncy`) | three motion tokens |
| Zoom navigation transition (`navigationTransition(.zoom)`) | optional: a row grows into its conversation |

### Colour

Values as in the prototype (`Look2`, `ThemePreview2.swift`). Contrast ratios are computed (WCAG).

| Token | Dark | Light | Role |
|---|---|---|---|
| `canvas` | `070A0C` | `F6F4EE` | behind everything |
| `surface1` | `151C20` | `FFFFFF` | cards, grouped rows |
| `surface2` | `202A2F` | `EEEBE2` | controls on a card, your own prompt |
| `surface3` | `2C383E` | `E4E0D4` | pressed, selected; hairline in dark |
| `well` | `050708` | `EFECE3` | code and commands: sunk below the card |
| `text1` | `E8EEEC` | `10201C` | 14.7 : 1 on surface1 (dark), 16.9 : 1 (light) |
| `text2` | `9AA8A5` | `54615D` | 7.0 : 1, 6.5 : 1 |
| `text3` | `7A8885` | `7C8884` | 4.7 : 1 dark; 3.7 : 1 light. Timestamps and counters only |
| `accent` | `6FE3A8` | `08724A` | starboard green: send, Allow, selection, links |
| `success` | `4CB782` | `15722F` | done, added lines; quieter than the accent |
| `attention` | `F2B84B` | `8F5400` | needs you. Nothing else is amber |
| `error` | `FF6B6B` | `B92B2B` | port red: Deny, failed, removed lines |
| `reasoning` | `8FB0C2` | `3F6272` | the reasoning row, as today (a blue-grey) |

- The steps between dark planes are 1.15, 1.18 and 1.22 to 1 (today: 1.1; iOS's own grouped background: 1.23).
  That is what lets the borders go.
- The neutrals lean slightly blue-green (sea at night) where today's lean green (phosphor). Text is whiter:
  `text1` goes from 11.4 : 1 to 14.7 : 1 on a card.
- Green stays the app's colour, a little cooler than GitHub's. The five jobs it has today are split: `accent`
  for pressing, `success` for results, the **agent's own colour** for "working" (the helm already does this,
  `SessionListView.swift:1948`).
- Allow is starboard green and Deny is port red: the navigation lights. It is the one place the nautical idea
  is spelled out in colour.
- Agent colours are unchanged (`Theme.swift:210-213`).
- **Light mode:** Code forces dark today (`TerminalLook.swift:84`). Night Bridge has a full light palette (the
  chart table, which keeps Standard's paper `FAF9F5` family), but **with the Code theme it stays always dark, as
  today**, unless a new "Appearance: Dark / System" choice is set to System. With Standard it follows the system, as today.
- Increase Contrast: borders come back on cards (the light-mode hairline in both schemes). Reduce Transparency:
  the system already draws glass as a solid fill.

### Surfaces and depth

| Plane | What | How |
|---|---|---|
| 0 | canvas | flat colour |
| 1 | content: cards, grouped rows, bubbles, wells | tonal fill; no border in dark, a hairline in light; no shadow |
| 2 | controls that float over content | Liquid Glass; one `GlassEffectContainer` per cluster |

A card that needs you is `surface1` mixed with 10 % amber (6 % in light), with an amber line of text at its top.
This replaces the 3 pt leading bar.

Glass only goes on views that exist once per screen. It is never put in a row of the conversation or a list
(cost per row, and it would break rule 2).

### Corner radii

Four tokens, each the previous plus its usual padding, so nested shapes are concentric:

| Token | Value | For |
|---|---|---|
| `chip` | 8 | tags, small tinted squares |
| `control` | 12 | buttons, fields, wells, tool-run blocks (14 where the block has 2 pt inner padding) |
| `card` | 20 | cards, grouped blocks, prompt bubbles |
| `float` | 26 | composer, pinned approval, sheets |

Single-line controls (toasts, filter chips) are capsules. All shapes use `.continuous`. In Classic, Code keeps its 6.

### Spacing

A 4 pt grid with room at the top: 2, 4, 8, 12, 16, 24, 32. Rows: 16 horizontal, 12 vertical, 64 pt minimum
height. Between groups: 24. The off-grid values (5, 7, 9, 10, 14) map to their nearest neighbour **only in the
views a rollout step already touches**; nothing is reformatted for its own sake.

### Type

Roles, not sizes. Each row uses at most three of them.

| Role | Mono interface (font unchanged) | System interface (opt-in) |
|---|---|---|
| `screenTitle` | title2 bold | largeTitle bold |
| `sectionTitle` | subheadline semibold | subheadline semibold |
| `rowTitle` | callout semibold | body semibold |
| `body` | callout | body |
| `button` | callout semibold | callout semibold |
| `meta` | caption | footnote |
| `micro` | caption2 medium (never on something you tap) | caption2 medium |
| `code` | footnote monospaced | footnote monospaced |

Monospace runs wide, so the mono column is one step smaller, as Code already does on the phone
(`Theme.swift:50-61`). All roles are text styles, so Dynamic Type and the app's own Text size setting keep working.

**Where I suggest changing the font, stated plainly.** Today Code sets everything in SF Mono. I suggest an
optional **"Interface font: Mono / System"**, default **Mono**:

- **Mono (default, today's font):** nothing changes face. Titles, buttons, labels, replies and code all stay
  monospaced. Night Bridge then only gives them the role sizes in the left column.
- **System:** the app's own words (screen titles, row titles, buttons, status words, settings) use SF Pro.
  Everything the machine said stays monospaced: commands, paths, diffs, tool lines, code blocks, numbers and
  times, and the whole conversation when its style is Terminal.

Why suggest it at all: with two faces, monospace starts to mean something again, titles can be larger without
running out of width, and long session names fit. Why it is off by default and last in the rollout: a font
change shipped once as a tidy-up and was a regression. The prototype shows both (`· mono kept` and
`· system font` previews) so the choice can be made by looking.

Not changed in either mode: the wording `[ Allow ]`, `[working…]`, `// reasoning`, `$ ` and `❯`
(`Theme.swift:31-80`, `TerminalLook.swift:186`), the reply font setting (Serif / Sans in Standard), the
conversation style setting, and both text size settings.

### Icons

- SF Symbols only, hierarchical rendering, weight tied to the text beside them (`.imageScale(.small)` plus the
  text's font, instead of a separate `.font(.caption2)` per icon).
- Filled symbols show a state (`hand.raised.fill`, `exclamationmark.circle.fill`, `checkmark.circle.fill`);
  outlined symbols are actions (`doc.on.doc`, `mic`, `plus`). Today the two are mixed (`checkmark` and `xmark`
  bare at `SessionDetailView.swift:1737-1738`, an outlined warning triangle at `:3641`).
- Tool symbols (`Theme.swift:272-285`) and agent glyphs (`:591-598`) stay as they are.
- The helm, the wheel mark and the boat are drawn, not symbols, and are the brand. They are not replaced.

### Motion

| Token | Curve | For |
|---|---|---|
| `quick` | `.snappy(duration: 0.2)` (today's only token) | a state changed: status, pressed, copied |
| `settle` | `.spring(response: 0.35, dampingFraction: 0.86)` | layout moved: expand reasoning, helpers open |
| `arrive` | `.bouncy(duration: 0.4, extraBounce: 0.1)` | one thing only: an approval card coming in |

- Countdown and counts roll (`.numericText`). Icon swaps use `.contentTransition(.symbolEffect(.replace))`, as
  `ActionIcon` already does (`SessionDetailView.swift:1682`).
- Buttons press to 0.97 scale.
- Reduce Motion: every token falls back to a 0.15 s opacity change; the boat and helm already stand still.
- No new always-running animation is added. The only ones remain the boat, the helm and the cursors.

### The boat, the helm, the reasoning row

- **Boat:** `SailingStrip` and `SailingBoat` (`SailingBoat.swift`) are not edited. They draw with
  `Theme.textPrimary`, `Theme.textSecondary` and `Theme.attention` (`:39-43`, `:101-108`, `:154-157`), so they
  take the new palette by themselves. Same place (under the header, `FamilyHost.swift:101-124`), same 26 pt
  height, same speed, same tap for the game, same three empty states (`Inbox.swift:959`,
  `SessionListView.swift:1377`, `SessionDetailView.swift:461`).
- **Helm:** `WorkingHelm` (`SessionDetailView.swift:4069-4113`) is not edited. It becomes the only moving thing
  in a list row, because "Working" loses its pill.
- **Reasoning:** still one collapsed row per turn, same label, same first-note preview, same colour role, same
  italic in Code (`TextFirst.swift:217-258`). The only additions: a 28 pt tap height, the `settle` spring on
  expand, and a 2 pt rule beside the expanded notes.

### Mac

- Catalyst follows the phone. The compact button metrics (`Theme.swift:432-443`) keep their sizes and take the
  `control` radius.
- Hover (`MacChrome.swift:30-45`) uses `surface3` instead of 6 % of the text colour, so hover and selection
  belong to the same scale.
- The native Mac app deploys to macOS 15 (`ios/project.yml:6`), where there is no Liquid Glass. `Theme.swift`,
  `TextFirst.swift`, `QuestionCard.swift`, `WorkStrip.swift` and `LeadRowView.swift` are compiled into it, so
  the floating modifier must be `if #available(macOS 26, iOS 26, *)` with `.regularMaterial` plus a hairline as
  the fallback.

## 3. Before and after, five screens

"Before" is today's code, shortened. "After" is how it would read with the tokens; the prototype has each one
running with fake data. `Theme.look.isBridge` is the one switch (see [Rollout](#4-rollout)).

The shared modifiers, from the prototype:

```swift
extension View {
    /// Plane 1: a tonal card. No border in the dark; a hairline on paper.
    func look2Card(tint: Color? = nil, radius: CGFloat = Look2.Radius.card) -> some View
    /// Plane 2: Liquid Glass. Once per screen, never in a row.
    func look2Floating(tint: Color? = nil, radius: CGFloat = Look2.Radius.float) -> some View {
        glassEffect(tint.map { .regular.tint($0.opacity(0.12)) } ?? .regular, in: .rect(cornerRadius: radius))
    }
    /// Code and commands: sunk below the card they sit on.
    func look2Well() -> some View {
        padding(Look2.Space.md)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Look2.well, in: .rect(cornerRadius: Look2.Radius.control))
    }
}
```

### 3.1 Session list

Before (`SessionListView.swift:1821-1845`, `:1960-1971`, `:2193-2195`):

```swift
// every block: fill + 1 pt border + optional 3 pt bar
shape.fill(Theme.surface)
    .overlay(shape.strokeBorder(Theme.hairline, lineWidth: 1))
    .overlay(alignment: .leading) { if let accentBar { Rectangle().fill(accentBar).frame(width: 3) } }

// "Working" is a filled pill at caption size
HStack(spacing: 5) { WorkingHelm(color: tint).frame(width: 15, height: 15); Text(Seaway.label(activity)) }
    .font(.caption.weight(.medium))
    .padding(.horizontal, 8).padding(.vertical, 4)
    .background(Theme.bubble, in: Capsule())

// row
.padding(.horizontal, 14).padding(.vertical, 10)
.frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
```

After:

```swift
// block: tone only; the "Needs you" block is tinted, the others plain
VStack(spacing: 0) { rows }.look2Card(tint: needsYou ? Look2.attention : nil)

// status: a line of words; only "needs you" and "failed" get colour
HStack(spacing: 6) {
    WorkingHelm(color: agentTint).frame(width: 14, height: 14)
    Text(Seaway.label(activity)).foregroundStyle(Look2.text2)
}
.font(type.meta).imageScale(.small)

// row: on the grid, taller, the time in tabular digits at the edge
.padding(.horizontal, Look2.Space.lg).padding(.vertical, Look2.Space.md)
.frame(minHeight: 64)
```

- Sections are spaced 24 apart, with a title in `sectionTitle`. Rows in a block are divided by a hairline inset
  to the text.
- Same content per row: avatar, name, machine tag, worker tag, branch and overlap badges, status, time,
  helper avatars.
- The bar: the solid fill at `:451-452` was a deliberate choice ("rows scroll away under it"). The modern
  equivalent that keeps that intent is `.scrollEdgeEffectStyle(.hard, for: .top)`: a clean cut-off drawn by the
  system, with the large title collapsing into it. I would keep the solid bar until the owner has seen both.
- Touches the list: needs the UI tap and flow tests and the big-session timing run.

### 3.2 Conversation

Before (`SessionDetailView.swift:1413-1417`, `:1718-1726`, `:1737-1738`):

```swift
// your prompt: bubble + outline box in Code
Text(Theme.selected.promptPrefix + text)
    .padding(.horizontal, 14).padding(.vertical, 9)
    .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous))
    .codeOutline()

// each tool call: its own 8 pt box, same colour as every other surface
.padding(.horizontal, 10).padding(.vertical, bare ? 7 : 6)
.background(bare ? AnyShapeStyle(Color.clear) : AnyShapeStyle(Theme.surface), in: RoundedRectangle(cornerRadius: 8))

case .completed: Image(systemName: "checkmark").foregroundStyle(.green).font(.caption2.bold())
case .failed: Image(systemName: "xmark").foregroundStyle(.red).font(.caption2.bold())
```

After:

```swift
// your prompt: one tone up from the cards, no outline
Text(Theme.selected.promptPrefix + text)
    .padding(.horizontal, 14).padding(.vertical, 10)
    .background(Look2.surface2, in: .rect(cornerRadius: Look2.Radius.card))

// a run of tool calls: one block, rows 36 pt high, no box per row
VStack(spacing: 0) { toolLines }.look2Card(radius: Look2.Radius.control + 2)

Image(systemName: ok ? "checkmark" : "xmark").fontWeight(.bold)
    .foregroundStyle(ok ? Look2.success : Look2.error)

// code blocks and commands
Text(code).font(type.code).look2Well()
```

- Replies stay unboxed text on the canvas, with a little more line spacing (3 pt).
- The turn rule and time (`TerminalTurn`, `TerminalLook.swift:222-234`) stay; the time uses `micro` with tabular digits.
- The reasoning row: see above. Same row, same content.
- The terminal style keeps `❯`, `$`, `↳`, `✎` and its folded output; only the colours and the well change.
- Syntax colours all come from tokens: `success` for strings and `attention` for numbers (as today,
  `SyntaxColor.swift:84-85`), and `reasoning` for keywords instead of the fixed purple at `:88`.
- Touches conversation rows: needs the big-session timing run. Rows stay `Equatable`; the look is read the
  way `Theme.selected` is today (the observable preference at `Theme.swift:84-96`), so no new per-row
  environment value and no new observation of sessions or timelines.

### 3.3 Approval card

Before (`SessionDetailView.swift:1879-1883`, `:1911-1913`, `:2190-2197`, `Theme.swift:345-351`):

```swift
Image(systemName: "hand.raised.fill").font(.caption.weight(.medium)).foregroundStyle(Theme.attention)
Text(item.isOpen ? "Allow this?" : "Permission").font(.subheadline.weight(.semibold))

command.padding(10)
    .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))

// option button
.padding(.horizontal, Theme.Spacing.md).padding(.vertical, 10)
.background(primary ? AnyShapeStyle(Theme.solid) : AnyShapeStyle(deny ? Color.clear : Theme.bubble),
            in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))

// card: surface + hairline + 3 pt amber bar
content.styrmanCard(accentBar: accentBar, filled: filled, codeTitle: codeTitle)
```

After:

```swift
VStack(alignment: .leading, spacing: Look2.Space.md) {
    HStack(spacing: Look2.Space.sm) {
        Image(systemName: "hand.raised.fill").foregroundStyle(Look2.attention)
        Text("Allow this?").font(type.rowTitle)
        Spacer()
        Text(remaining).font(type.meta).monospacedDigit().contentTransition(.numericText(countsDown: true))
    }
    Text(reason).font(type.meta).foregroundStyle(Look2.text2)
    Text(command).font(type.code).look2Well()
    HStack(spacing: Look2.Space.sm) {
        Button(denyLabel) { … }.buttonStyle(Look2ButtonStyle(kind: .deny))    // port red on a red wash
        Button(allowLabel) { … }.buttonStyle(Look2ButtonStyle(kind: .allow))  // starboard green, filled
    }
    Button { … } label: { Label("Always for this repo", systemImage: "checkmark.shield") }
        .buttonStyle(Look2ButtonStyle())
}
.padding(Look2.Space.lg)
.look2Floating(tint: Look2.attention)   // pinned above the composer: glass with an amber cast
```

- The pinned card is the app's most important moment, so it is the one content-like thing that floats. The
  same card inside the Inbox or the scrolled-back conversation is a plane-1 card with the amber tint, not glass.
- Buttons are 48 pt high, side by side, Allow on the right under the thumb. Labels come from the same functions
  as today (`approvalLabel`, `Theme.swift:77-80`), so Code keeps `[ Allow ]` / `[ Deny ]`.
- The terminal-style card (`:1810-1863`) keeps its text layout and `[y] approve` / `[n] deny` wording; the two
  words become real buttons of the same two styles at a compact height.
- It arrives with `arrive` and the existing haptics (`:2048-2049`).
- All options, the "Always…" menu, the countdown, "Waiting for an approver", "Show all" and the Mac shortcut
  hints stay.
- `QuestionCard.swift` takes the same shell and button styles.

### 3.4 Composer

Before (`SessionDetailView.swift:2819-2821`, `:2903-2908`, `:3135-3143`):

```swift
Image(systemName: "plus").font(.body.weight(.medium)).frame(width: 34, height: 34)

Image(systemName: "arrow.up").font(.subheadline.weight(.semibold))
    .frame(width: 32, height: 32)
    .background(canSend || sending ? (codeTint ?? Theme.solid) : Theme.bubble, in: Circle())

// an opaque box with a border, on an opaque band
.background(Theme.agentHint(terminal ? Theme.canvas : Theme.surface, codeTint, by: 0), in: RoundedRectangle(…))
.overlay(RoundedRectangle(…).strokeBorder(Theme.border, lineWidth: 1))
…
.background(Theme.canvas)
```

After:

```swift
Image(systemName: "plus").frame(width: 44, height: 44)

Image(systemName: showsStop ? "stop.fill" : "arrow.up").fontWeight(.bold)
    .contentTransition(.symbolEffect(.replace))
    .foregroundStyle(Look2.onAccent)
    .frame(width: 36, height: 36)
    .background(canSend ? (codeTint ?? Look2.accent) : Look2.surface2, in: Circle())
    .frame(width: 44, height: 44)            // the target, larger than the disc

// the box floats; the conversation passes under it
.padding(Look2.Space.sm)
.look2Floating()                              // radius 26
// and no canvas band behind it; the scroll view gets .scrollEdgeEffectStyle(.soft, for: .bottom)
```

- Same controls in the same order: attach menu, model menu, dictation, send or stop, attachments, quote,
  follow-up preview.
- The agent's tint on the send button in Code (`codeTint`) is kept.
- The message field itself (`MessageField.swift`) is not restyled apart from its placeholder colour (`text3`).
  Its Mac text view and its sizing code are not touched.
- Touches the conversation view: UI tap and flow tests, big-session timing run. One thing to check on a device:
  glass over a long streaming conversation must not cost frames; if it does, the fallback is `surface1` at
  full opacity with the same shape.

### 3.5 Inbox

Before (`Inbox.swift:1125-1127`, `:1146`, `:1152`, `:143`):

```swift
.padding(Theme.Spacing.lg)
.styrmanCard(accentBar: permission != nil ? Theme.attention : (session.status == .error ? Theme.error : nil), …)

AgentSquareAvatar(agent: session.agent, size: 40, radius: 11)
Text(title).font(.headline.weight(.semibold))

// undo toast
.background(.regularMaterial, in: Capsule())
```

After:

```swift
VStack(alignment: .leading, spacing: Look2.Space.md) {
    Label("Needs approval · 2 min", systemImage: "hand.raised.fill")   // says why it is here, in amber
        .font(type.micro).foregroundStyle(Look2.attention)
    header                                                             // avatar 40, title in rowTitle
    Text(command).font(type.code).look2Well()
    HStack(spacing: Look2.Space.sm) { deny; allow }                    // same two styles as 3.3
}
.padding(Look2.Space.lg)
.look2Card(tint: permission != nil ? Look2.attention : session.status == .error ? Look2.error : nil)

// undo toast
.glassEffect(.regular.interactive(), in: .capsule)
```

- The 3 pt bar becomes a tint over the whole card plus a line of words. It reads at a glance and under VoiceOver.
- Cards are 12 apart. The segmented filter (`:468-473`) is left to the system, which already draws it in the
  current style.
- The empty state keeps the boat (`:959`); "Nothing needs you" is set in `rowTitle`.
- Saved views, the deck fold, the admin approval card and the digest row take the same card and nothing else.
- The reply field inside a card (`:1262-1275`) takes the composer's shape at `control` radius, without glass
  (it is in a row).

## 4. Rollout

One switch for everything: a new setting **Look: Classic / Night Bridge**, stored under a new key `appLook`,
default `classic`. Classic is today's rendering and stays the default until the owner changes it. Each step
below is a separate, revertible commit; with the switch on Classic, every step is invisible.

`scripts/check defaults` will report the new key. It is a new setting, not a changed default; after the owner's
OK run `scripts/check defaults --update` and say so in the commit. No existing key or default changes in any step.

How the switch reaches the views: `Theme.canvas`, `Theme.surface` and the other colour accessors are computed
(`Theme.swift:230-259`) and are read about 1,400 times. Give `Theme.Palette` one more column and let the
accessors choose by look, and every screen is recoloured without editing a view.

| # | Step | Files | Risk | Needs |
|---|---|---|---|---|
| 0 | The switch, the picker in Settings, the tokens (`Radius`, `Space`, `Motion`, type roles). No visible change | `Theme.swift`, `SettingsView.swift`, `Mac/MacSettingsView.swift`, `settings-defaults.txt` | lowest | app unit tests; a test that Classic returns today's values for every token |
| 1 | Colour: the Night Bridge column in `Palette`, dark and light | `Theme.swift` | low | look at every screen once; no view code changes |
| 2 | Shapes: `styrmanCard`, `rowBlock`, the three button styles, `StatusChip`, avatars read the tokens (tone, no border, radii, 48 pt buttons) | `Theme.swift`, `rowBlock` in `SessionListView.swift` | low to medium. `rowBlock` is used by the list | UI tap and flow tests |
| 3 | Glass on things that already float: undo toast, jump-to-latest, banners, the two capsules in the header | `Inbox.swift:143`, `SessionDetailView.swift:213`, `:269`, `:541`, `:559`, others listed in the diagnosis | low; each is one line | check Reduce Transparency; native Mac fallback |
| 4 | Inbox cards, the approval card, the question card | `Inbox.swift`, `QuestionCard.swift`, `PermissionCard` in `SessionDetailView.swift` | medium: the approval card is pinned in the conversation | UI tap and flow tests; approve and deny from phone and Mac |
| 5 | Composer: floating, 44 pt targets, soft bottom edge | `Composer` in `SessionDetailView.swift`, `FamilyHost.swift` for the band | medium | **big-session timing run**; keyboard, dictation, attachments, Mac paste |
| 6 | Session list rows and sections; Mac sidebar rows | `SessionListView.swift`, `LeadRowView.swift`, `WorkStrip.swift` | medium | **big-session timing run**, UI tap and flow tests, narrow Mac sidebar |
| 7 | Conversation rows: prompt bubble, tool-run block, wells, theme colours for results and syntax | `SessionDetailView.swift` (`TimelineRow`, `ToolCallRow`), `TerminalLook.swift`, `TextFirst.swift`, `SyntaxColor.swift`, `Mac/MacConversationView.swift` | high: every row of every conversation | **big-session timing run**; scroll position while streaming; rows stay `Equatable` |
| 8 | Optional: "Appearance: Dark / System" for Code, default Dark | `TerminalLook.swift:84` | low | new key, default keeps today's behaviour |
| 9 | Optional, last: "Interface font: Mono / System", default Mono | `TerminalLook.swift:83`, the type roles | highest for the owner: this is the font | new key, default Mono; decide from the previews first |
| 10 | Optional: zoom transition from a row into its conversation | navigation in `SessionListView.swift` | medium: navigation | **big-session timing run**; can be skipped entirely |

Rules for every step, from AGENTS.md's SwiftUI section:

- No new closure or rebuilt struct in the environment. The look is read like `Theme.selected`: one observable
  preference that changes only when the setting is flipped.
- No `.background { }` or `.overlay { }` that needs an environment object placed after `.environment(x)`. The
  modifiers above take colours as arguments.
- Glass and any animation never go inside a conversation or list row.
- No row gains an observation of sessions or timelines. Steps 5 to 7 change modifiers, not what a row reads.
- `scripts/check removals` after each step. Expected: nothing removed. The 3 pt bar and the borders are still
  drawn in Classic.

A sensible stopping point is after step 3: new colours, depth, shapes and glass everywhere, with only `Theme.swift`
and a dozen one-line edits changed, and none of the three views that need the timing run touched.

## 5. Prototype

`ios/Styrman/Views/ThemePreview2.swift`

- Previews only, inside `#if DEBUG`. Nothing references it. It has its own tokens (`Look2`) and fake data; from
  the app it uses only `SailingStrip` and `WorkingHelm`, to show them unchanged in the new surroundings.
- Ten previews: the list (dark with mono kept, dark with the system font, light), the conversation with the
  composer (the same three), the approval card (dark over the conversation, light), the Inbox (dark, and light
  with the system font).
- Checked: the file type-checks on its own against the iOS 26 simulator SDK in Swift 6 mode
  (`swiftc -typecheck`, with two stub views standing in for the boat and helm). Not checked: it has not been
  built as part of the app or looked at in Xcode's canvas, because builds and simulators were off limits.
- To see it: `cd ios && xcodegen`, open the file in Xcode and use the canvas. Running xcodegen adds the file to
  the project; `git checkout ios/Styrman.xcodeproj` afterwards if the proposal is not taken.

## Choices I made without asking

- **One switch beside the theme, not a third theme.** `isCode` is tested 92 times in 22 files; a third `AppTheme`
  case would force a decision at each. A separate look leaves those alone, and Standard and Code both get the
  new look.
- **Green stays.** A new accent (blue, amber) would be more of a change than the brief asks for, and green is
  the terminal's colour.
- **Code stays always dark** under the new look unless asked otherwise.
- **The wording in Code stays** (`[ Allow ]`, `[working…]`, `// reasoning`).
- **The solid bar on the session list stays** until the owner has compared it with the system's edge effect.
- The prototype is named `ThemePreview2.swift` as the brief suggested.

## Suggestions (not part of the plan)

- In Night Bridge, drop the brackets from real buttons (`[ Allow ]` to `Allow`), keeping them for status words.
  A filled button no longer needs them to look like a button.
- Tint the boat's water line with the accent. It would need an edit to `SailingBoat.swift`, so it is left out.
- Replace the raw `.orange` / `.green` / `.red` uses listed in diagnosis 6 with theme colours in Classic too.
  It would change Classic slightly, so it needs its own OK.
- An accent picker (green, amber, blue) once the palette has a single accent token.
- A pass over the fixed point sizes (`.system(size: 10)` and friends) so they follow Dynamic Type.
