import SwiftUI
import VisionKit

/// First run: scan the QR code from `styr pair`, or type the address and code.
struct PairingView: View {
    /// Pairing one more machine (in a sheet, with a way back).
    var adding = false
    var onBack: (() -> Void)? = nil
    @Environment(\.startDemo) private var startDemo
    @Environment(\.dismiss) private var dismiss
    @State private var scanned: PairingLink?
    @State private var showManual = false
    @State private var scannerFailed = false
    @State private var scanAttempt = 0

    private var intro: LocalizedStringKey {
        #if targetEnvironment(macCatalyst)
        "Steer the agents on your Macs from here, like from your iPhone."
        #else
        adding ? "On the other machine, run **styr pair** and point the camera at the QR code."
               : "On your Mac, run **styr pair** and point the camera at the QR code."
        #endif
    }

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: 24) {
                    VStack(spacing: 12) {
                        WheelMark(size: 72)
                        Text(adding ? "Add a machine" : "Pair with your Mac")
                            .font(.title.bold())
                            .multilineTextAlignment(.center)
                        Text(intro)
                            .multilineTextAlignment(.center)
                            .foregroundStyle(.secondary)
                    }
                    .padding(.top, 24)

                    if QRScanner.isAvailable && !scannerFailed {
                        QRScanner(onLink: { scanned = $0 }, onFailure: { scannerFailed = true })
                            .id(scanAttempt)
                            .clipShape(RoundedRectangle(cornerRadius: 20))
                            .overlay(RoundedRectangle(cornerRadius: 20).strokeBorder(.quaternary))
                            .frame(height: 320)
                    } else {
                        #if targetEnvironment(macCatalyst)
                        // No camera to scan with: `styr pair` prints a link that opens here.
                        ContentUnavailableView(
                            "Open the pairing link",
                            systemImage: "link",
                            description: Text("In Terminal, run **styr pair** on the machine and open the link it prints, or enter the address and code."))
                            .frame(minHeight: 220)
                        #else
                        ContentUnavailableView(
                            "Camera unavailable",
                            systemImage: "qrcode.viewfinder",
                            description: Text("Scan the code with the Camera app, or enter it by hand."))
                            .frame(minHeight: 220)
                        #endif
                    }

                    Button("Enter address and code") { showManual = true }
                        .buttonStyle(.bordered)
                    #if !targetEnvironment(macCatalyst)
                    if !adding, let startDemo {
                        Button("Try a demo", action: startDemo)
                            .buttonStyle(.bordered)
                    }
                    #endif
                }
                .frame(maxWidth: .infinity)
                .padding(.horizontal, 24)
                .padding(.bottom, 24)
            }
            .navigationTitle("Styrman")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                if adding { ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } } }
                if let onBack {
                    ToolbarItem(placement: .cancellationAction) { Button("Sessions", action: onBack) }
                }
            }
            .waitingSheet(item: $scanned, onDismiss: { scanAttempt += 1 }) { link in ConfirmPairingView(link: link) }
            .waitingSheet(isPresented: $showManual) { ManualPairingView() }
        }
    }
}

struct ConfirmPairingView: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    let link: PairingLink
    @State private var working = false
    @State private var error: String?
    @State private var challenge: SignInChallenge?
    @State private var loadingChallenge = false
    @State private var customClientIDs: [String: String] = [:]
    #if DEBUG
    private var isFixture = false

    init(link: PairingLink) {
        self.link = link
    }

    init(link: PairingLink, fixtureChallenge: SignInChallenge) {
        self.link = link
        self._challenge = State(initialValue: fixtureChallenge)
        self.isFixture = true
    }
    #endif

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: Theme.Spacing.lg) {
                    VStack(spacing: Theme.Spacing.sm) {
                        WheelMark(size: 56)
                        Text("Pair with \(link.host)?")
                            .font(.title2.bold())
                            .foregroundStyle(Theme.textPrimary)
                            .multilineTextAlignment(.center)
                        Text(link.wsURL.host() ?? "")
                            .font(Theme.mono)
                            .foregroundStyle(Theme.textSecondary)
                        if link.requiresSignIn {
                            Text("This Mac uses Team mode. Sign in with your work account to finish pairing.")
                                .font(.footnote)
                                .foregroundStyle(Theme.textSecondary)
                                .multilineTextAlignment(.center)
                                .padding(.top, 2)
                        }
                    }

                    if let error {
                        HStack(alignment: .top, spacing: Theme.Spacing.sm) {
                            Image(systemName: "exclamationmark.triangle.fill")
                                .foregroundStyle(Theme.error)
                            Text(error)
                                .font(.callout)
                                .foregroundStyle(Theme.textPrimary)
                                .fixedSize(horizontal: false, vertical: true)
                            Spacer(minLength: 0)
                        }
                        .padding(Theme.Spacing.md)
                        .styrmanCard(accentBar: Theme.error)
                    }

                    if link.requiresSignIn {
                        signInSection
                    } else {
                        Button {
                            Task { await pair(proof: nil) }
                        } label: {
                            if working {
                                ProgressView().tint(Theme.onSolid)
                            } else {
                                Text("Pair")
                            }
                        }
                        .buttonStyle(StyrmanPrimaryButtonStyle(fullWidth: true))
                        .disabled(working)
                    }
                }
                .padding(24)
                .frame(maxWidth: 520)
                .frame(maxWidth: .infinity)
            }
            .background(Theme.canvas)
            .navigationTitle(link.requiresSignIn ? "Sign in to pair" : "Pair")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } } }
            .task {
                #if DEBUG
                if isFixture { return }
                #endif
                if link.requiresSignIn, challenge == nil {
                    await loadChallenge()
                }
            }
        }
        .presentationDetents(link.requiresSignIn ? [.medium, .large] : [.medium])
    }

    @ViewBuilder
    private var signInSection: some View {
        if loadingChallenge {
            ProgressView("Checking sign-in options…")
                .padding(.vertical, Theme.Spacing.lg)
        } else if let challenge {
            if challenge.providers.isEmpty {
                ContentUnavailableView(
                    "No sign-in provider configured",
                    systemImage: "person.crop.circle.badge.exclamationmark",
                    description: Text("Ask a Styrman owner to configure Google or Microsoft sign-in on this Mac.")
                )
            } else {
                VStack(spacing: Theme.Spacing.sm) {
                    ForEach(Array(challenge.providers.enumerated()), id: \.element.id) { idx, offer in
                        if let idp = offer.identityProvider {
                            let resolved = resolvedClientID(for: offer, idp: idp)
                            VStack(spacing: Theme.Spacing.xs) {
                                if resolved == nil {
                                    TextField("\(idp.displayName) OAuth Client ID", text: Binding(
                                        get: { customClientIDs[offer.provider] ?? "" },
                                        set: { customClientIDs[offer.provider] = $0 }
                                    ))
                                    .textInputAutocapitalization(.never)
                                    .autocorrectionDisabled()
                                    .font(Theme.mono)
                                    .padding(Theme.Spacing.sm)
                                    .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                                }
                                Button {
                                    Task { await signInAndPair(offer: offer, idp: idp, nonce: challenge.nonce) }
                                } label: {
                                    if working {
                                        ProgressView()
                                    } else {
                                        Label("Sign in with \(idp.displayName)", systemImage: idp == .google ? "g.circle.fill" : "building.2.fill")
                                    }
                                }
                                .buttonStyle(idx == 0 ? AnyButtonStyle(StyrmanPrimaryButtonStyle(fullWidth: true))
                                                      : AnyButtonStyle(StyrmanSecondaryButtonStyle(fullWidth: true)))
                                .disabled(working || (resolvedClientID(for: offer, idp: idp) == nil))
                            }
                        }
                    }
                }
            }
        } else {
            Button("Try again") {
                Task { await loadChallenge() }
            }
            .buttonStyle(StyrmanSecondaryButtonStyle(fullWidth: true))
            .disabled(loadingChallenge)
        }
    }

    private func resolvedClientID(for offer: SignInProvider, idp: IdentityProvider) -> String? {
        let fromServer = offer.clientId.trimmingCharacters(in: .whitespacesAndNewlines)
        if !fromServer.isEmpty { return fromServer }
        if let fromBundle = SignIn.clientID(for: idp) { return fromBundle }
        let fromUser = (customClientIDs[offer.provider] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        return fromUser.isEmpty ? nil : fromUser
    }

    private func loadChallenge() async {
        loadingChallenge = true
        error = nil
        defer { loadingChallenge = false }
        do {
            challenge = try await TeamAPI.pairChallenge(httpBase: link.httpBase, code: link.code)
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func signInAndPair(offer: SignInProvider, idp: IdentityProvider, nonce: String) async {
        working = true
        error = nil
        defer { working = false }
        do {
            let clientID = resolvedClientID(for: offer, idp: idp)
            let token = try await SignIn.idToken(
                provider: idp,
                nonce: nonce,
                clientID: clientID,
                authority: offer.authority
            )
            try await machines.pair(
                with: link,
                deviceName: Pairing.deviceName,
                proof: SignInProof(provider: offer.provider, idToken: token)
            )
            dismiss()
        } catch SignInError.cancelled {
            // User backed out of the browser sheet; keep the challenge intact.
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func pair(proof: SignInProof?) async {
        working = true
        error = nil
        defer { working = false }
        do {
            try await machines.pair(with: link, deviceName: Pairing.deviceName, proof: proof)
            dismiss()
        } catch {
            self.error = error.localizedDescription
        }
    }
}

private struct AnyButtonStyle: ButtonStyle {
    private let _makeBody: (Configuration) -> AnyView
    init<S: ButtonStyle>(_ style: S) {
        _makeBody = { AnyView(style.makeBody(configuration: $0)) }
    }
    func makeBody(configuration: Configuration) -> some View {
        _makeBody(configuration)
    }
}

struct ManualPairingView: View {
    @Environment(\.dismiss) private var dismiss
    @State private var address = ""
    @State private var code = ""
    @State private var link: PairingLink?

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField("100.x.y.z:4719", text: $address)
                        .textInputAutocapitalization(.never).autocorrectionDisabled().keyboardType(.URL)
                        .font(Theme.mono)
                        .accessibilityLabel("Address")
                    TextField("Code", text: $code)
                        .textInputAutocapitalization(.characters).autocorrectionDisabled()
                        .font(Theme.mono)
                } footer: {
                    Text("Both are printed by `styr pair` under the QR code.")
                }
            }
            .navigationTitle("Enter code")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Next") { link = PairingLink(address: address, code: code) }
                        .disabled(PairingLink(address: address, code: code) == nil)
                }
            }
            .waitingSheet(item: $link, onDismiss: { dismiss() }) { ConfirmPairingView(link: $0) }
        }
    }
}

#if targetEnvironment(macCatalyst)
/// The Mac has no camera scanner: pair by address and code (or the link).
struct QRScanner: View {
    let onLink: (PairingLink) -> Void
    let onFailure: () -> Void
    static var isAvailable: Bool { false }
    var body: some View { EmptyView() }
}
#else
/// VisionKit QR scanner that reports the first valid pairing link.
struct QRScanner: UIViewControllerRepresentable {
    let onLink: (PairingLink) -> Void
    let onFailure: () -> Void

    @MainActor static var isAvailable: Bool {
        DataScannerViewController.isSupported && DataScannerViewController.isAvailable
    }

    func makeUIViewController(context: Context) -> DataScannerViewController {
        let vc = DataScannerViewController(
            recognizedDataTypes: [.barcode(symbologies: [.qr])],
            qualityLevel: .balanced,
            isHighlightingEnabled: true)
        vc.delegate = context.coordinator
        do {
            try vc.startScanning()
        } catch {
            Task { @MainActor in onFailure() }
        }
        return vc
    }

    func updateUIViewController(_ vc: DataScannerViewController, context: Context) {}

    func makeCoordinator() -> Coordinator { Coordinator(onLink: onLink) }

    final class Coordinator: NSObject, DataScannerViewControllerDelegate {
        let onLink: (PairingLink) -> Void
        init(onLink: @escaping (PairingLink) -> Void) { self.onLink = onLink }

        func dataScanner(_ scanner: DataScannerViewController, didAdd items: [RecognizedItem], allItems: [RecognizedItem]) {
            for item in items {
                if case .barcode(let b) = item, let s = b.payloadStringValue, let url = URL(string: s),
                   let link = PairingLink(url: url) {
                    scanner.stopScanning()
                    onLink(link)
                    return
                }
            }
        }
    }
}
#endif
