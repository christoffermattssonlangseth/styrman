import SwiftUI

/// Keeps the ship cards of every Mac coming while the Inbox is on screen.
struct ShipFeed: ViewModifier {
    @Environment(Machines.self) private var machines
    @State private var opened: [DaemonConnection] = []

    func body(content: Content) -> some View {
        content
            .onChange(of: machines.all.map(ObjectIdentifier.init), initial: true) { follow(machines.all) }
            .onDisappear { follow([]) }
            .onAppear { follow(machines.all) }
    }

    private func follow(_ wanted: [DaemonConnection]) {
        for connection in opened where !wanted.contains(where: { $0 === connection }) { connection.closeShip() }
        for connection in wanted where !opened.contains(where: { $0 === connection }) { connection.openShip() }
        opened = wanted
    }
}

/// One repository's ready work: what would ship, one button, then how it goes.
struct ShipCard: View {
    let card: ShipRepo
    let connection: DaemonConnection
    var machine: String?
    @State private var showsRecipe = false
    @State private var confirmsClear = false

    private var accent: Color {
        switch card.run?.outcome {
        case .undoFailed, .failed, .undone: Theme.error
        case .installed where card.items.isEmpty: Theme.live
        default: Theme.attention
        }
    }

    private var ready: Bool { connection.state == .connected && !connection.ship.pending }

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            if !Theme.selected.isCode {
                Label(card.headline, systemImage: "shippingbox")
                    .font(.headline)
                    .foregroundStyle(Theme.textPrimary)
            }
            if let machine {
                Text(machine).font(.footnote).foregroundStyle(Theme.textSecondary)
            }
            if let run = card.run { ShipRunView(run: run) }
            if let kept = card.run?.kept { recovery(kept) }
            if !card.isUnderWay {
                ForEach(card.items) { ShipItemRow(item: $0) }
                ForEach(Array(card.leftOut.enumerated()), id: \.offset) { _, out in
                    Text("Left out: \(out.title). \(out.reason)")
                        .font(.footnote)
                        .foregroundStyle(Theme.textSecondary)
                }
                if !card.items.isEmpty { actions }
            }
            if let blocked = card.blocked, !card.isUnderWay {
                Text(blocked).font(.footnote).foregroundStyle(Theme.attention)
            }
            if let error = connection.ship.error {
                Text(error).font(.footnote).foregroundStyle(Theme.error)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(Theme.Spacing.lg)
        .styrmanCard(accentBar: accent, codeTitle: card.headline)
        .accessibilityIdentifier("ship-card")
    }

    /// What a failed undo left, until the owner says that it's put right.
    private func recovery(_ kept: String) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            Text("Kept for you on the Mac: \(kept)")
                .font(.footnote)
                .foregroundStyle(Theme.textSecondary)
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
            Button("I've put it right", systemImage: "checkmark") { confirmsClear = true }
                .buttonStyle(.bordered)
                .disabled(!ready)
                .confirmationDialog("Remove what the ship left?", isPresented: $confirmsClear, titleVisibility: .visible) {
                    Button("Remove", role: .destructive) { connection.clearShip(card) }
                    Button("Cancel", role: .cancel) {}
                } message: {
                    Text("Its worktree and branch are deleted, with any files the undo left there. The backup stays.")
                }
        }
    }

    @ViewBuilder private var actions: some View {
        if card.needsAccept && !card.recipe.isEmpty {
            Text("Nothing ships until you accept these steps from .styrman/ship.toml. They run on your Mac.")
                .font(.footnote)
                .foregroundStyle(Theme.textSecondary)
            ShipRecipeView(steps: card.recipe)
            Button("Accept steps", systemImage: "checkmark") { connection.acceptShip(card) }
                .buttonStyle(.borderedProminent)
                .disabled(!ready)
        } else if !card.recipe.isEmpty {
            DisclosureGroup("Steps", isExpanded: $showsRecipe) { ShipRecipeView(steps: card.recipe) }
                .font(.footnote)
                .tint(Theme.textSecondary)
            Button("Ship \(ShipRepo.changes(card.items.count))", systemImage: "shippingbox") {
                connection.startShip(card)
            }
            .buttonStyle(.borderedProminent)
            .disabled(!ready || !card.canShip)
            .accessibilityIdentifier("ship-button")
        }
    }
}

private struct ShipItemRow: View {
    let item: ShipRepo.Item

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack(alignment: .firstTextBaseline) {
                Text(item.title).font(.subheadline.weight(.semibold)).foregroundStyle(Theme.textPrimary)
                Spacer(minLength: Theme.Spacing.sm)
                Text(item.commit.prefix(8)).font(.caption.monospaced()).foregroundStyle(Theme.textSecondary)
            }
            Text(item.detail)
                .font(.footnote)
                .foregroundStyle(item.checks?.isBad == true ? Theme.error : Theme.textSecondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .accessibilityElement(children: .combine)
    }
}

/// The recipe's commands, to read before accepting.
private struct ShipRecipeView: View {
    let steps: [ShipRepo.RecipeStep]

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            ForEach(Array(steps.enumerated()), id: \.offset) { _, step in
                VStack(alignment: .leading, spacing: 2) {
                    Text(step.kind == .undo ? "Undo, if the install or health check fails" : step.kind.label)
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(Theme.textPrimary)
                    ForEach(Array(step.commands.enumerated()), id: \.offset) { _, command in
                        Text(command)
                            .font(.caption.monospaced())
                            .foregroundStyle(Theme.textSecondary)
                            .textSelection(.enabled)
                    }
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(Theme.Spacing.sm)
        .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: 6))
    }
}

/// A run's steps as they go, and how it ended.
private struct ShipRunView: View {
    let run: ShipRepo.Run

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
            if !run.titles.isEmpty {
                Text(run.titles.joined(separator: ", ")).font(.footnote).foregroundStyle(Theme.textSecondary)
            }
            if run.outcome == .queued {
                Text("Waiting its turn in Workload.").font(.footnote).foregroundStyle(Theme.textSecondary)
            } else {
                // What was never needed (an undo, mostly) isn't news once it's over.
                ForEach(Array(run.steps.filter { run.outcome.isUnderWay || $0.state != .skipped }.enumerated()),
                        id: \.offset) { _, step in
                    ShipStepRow(step: step)
                }
            }
            if let message = run.message {
                Text(message)
                    .font(.footnote.weight(.medium))
                    .foregroundStyle(run.outcome == .undoFailed ? Theme.error : Theme.textPrimary)
            }
        }
    }
}

private struct ShipStepRow: View {
    let step: ShipRepo.Step

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack(spacing: Theme.Spacing.sm) {
                icon.frame(width: 16)
                Text(step.kind.label).font(.footnote).foregroundStyle(Theme.textPrimary)
                if let summary = step.summary {
                    Text(summary).font(.footnote).foregroundStyle(Theme.textSecondary).lineLimit(2)
                }
            }
            if let output = step.output {
                DisclosureGroup("Output") {
                    Text(output)
                        .font(.caption.monospaced())
                        .foregroundStyle(Theme.textSecondary)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                .font(.footnote)
                .tint(Theme.textSecondary)
            }
        }
    }

    @ViewBuilder private var icon: some View {
        switch step.state {
        case .running: ProgressView().controlSize(.mini).accessibilityLabel("Running")
        case .passed: Image(systemName: "checkmark").foregroundStyle(Theme.live).accessibilityLabel("Passed")
        case .failed: Image(systemName: "xmark").foregroundStyle(Theme.error).accessibilityLabel("Failed")
        case .skipped: Image(systemName: "minus").foregroundStyle(Theme.textSecondary).accessibilityLabel("Skipped")
        case .waiting, .unknown:
            Image(systemName: "circle").foregroundStyle(Theme.textSecondary).accessibilityLabel("Waiting")
        }
    }
}
