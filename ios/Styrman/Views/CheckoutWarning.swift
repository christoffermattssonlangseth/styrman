import SwiftUI

struct CheckoutWarning: View {
    let peers: [CheckoutPeer]
    var startInOwnBranch: (() -> Void)?

    nonisolated static func message(for peers: [CheckoutPeer]) -> String? {
        guard let peer = peers.first else { return nil }
        if peers.count > 1 {
            return "\(peers.count) sessions are working in this checkout"
        }
        let name = peer.name.flatMap { $0.isEmpty ? nil : $0 }
            ?? "\(peer.agent.displayName) \(peer.id.suffix(8))"
        return "\(name) is working in this checkout"
    }

    var body: some View {
        if let message = Self.message(for: peers) {
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 8) {
                    warning(message).fixedSize(horizontal: true, vertical: false)
                    action
                }
                VStack(alignment: .leading, spacing: 4) {
                    warning(message)
                    action
                }
            }
            .font(.caption)
            .padding(.horizontal, 12)
        }
    }

    private func warning(_ message: String) -> some View {
        Text(message)
            .foregroundStyle(.secondary)
            .lineLimit(1)
    }

    @ViewBuilder private var action: some View {
        if let startInOwnBranch {
            Button("Start in its own branch", action: startInOwnBranch)
                .buttonStyle(.borderless)
        }
    }
}
