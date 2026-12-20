// A file an agent showed you (`styr show`): images inline, other files (PDF, SVG)
// as a card. Tap either to open it full screen with Quick Look (zoom, share, save).

import QuickLook
import SwiftUI

struct SharedFileRow: View {
    @Environment(DaemonConnection.self) private var connection
    let file: SharedFile
    let sessionId: String

    @State private var image: UIImage?
    @State private var failed: String?
    /// Why opening the file failed; kept apart from `failed`, which is the thumbnail's.
    @State private var openError: String?
    @State private var preview: URL?
    /// True while the file is fetched from the Mac before Quick Look opens.
    @State private var opening = false

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button(action: open) {
                if file.isImage, let image {
                    Image(uiImage: image)
                        .resizable()
                        .scaledToFit()
                        .frame(maxWidth: .infinity, maxHeight: 360, alignment: .leading)
                        .clipShape(RoundedRectangle(cornerRadius: 14, style: .continuous))
                        .overlay(RoundedRectangle(cornerRadius: 14, style: .continuous).strokeBorder(Theme.hairline))
                } else if file.isImage, failed == nil {
                    RoundedRectangle(cornerRadius: 14, style: .continuous)
                        .fill(Theme.codeFill)
                        .frame(maxWidth: .infinity).frame(height: 200)
                        .overlay(ProgressView())
                } else {
                    card
                }
            }
            .buttonStyle(.plain)
            // Fetching it from the Mac takes a moment: say so, as the link path does.
            .overlay(alignment: .center) {
                if opening {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text("Opening…").font(.footnote.weight(.medium)).lineLimit(1)
                    }
                    .padding(.horizontal, 14).padding(.vertical, 9)
                    .background(.regularMaterial, in: Capsule())
                    .transition(.opacity)
                    .accessibilityElement(children: .combine)
                }
            }
            .animation(.snappy, value: opening)
            .accessibilityLabel(file.caption ?? file.name)
            .accessibilityHint("Opens it full screen")
            if let caption = file.caption {
                Text(caption).font(.footnote).foregroundStyle(Theme.textSecondary)
            }
            if let failed {
                Text(failed).font(.caption).foregroundStyle(.secondary)
            }
            if let openError {
                Text(openError).font(.caption).foregroundStyle(.secondary)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .task(id: file.file) { if file.isImage { await loadImage() } }
        .quickLookPreview($preview)
    }

    private var card: some View {
        HStack(spacing: 12) {
            Image(systemName: file.mime == "application/pdf" ? "doc.richtext" : file.mime.hasPrefix("image/") ? "photo" : "doc.text")
                .font(.title2).foregroundStyle(.secondary)
                .frame(width: 44, height: 44)
                .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
            VStack(alignment: .leading, spacing: 2) {
                Text(file.name).font(.subheadline.weight(.medium)).foregroundStyle(Theme.textPrimary).lineLimit(1)
                Text(ByteCountFormatter.string(fromByteCount: file.bytes, countStyle: .file))
                    .font(.caption).foregroundStyle(.secondary)
            }
            Spacer(minLength: 0)
            Image(systemName: "chevron.right").font(.caption.weight(.semibold)).foregroundStyle(.tertiary)
        }
        .padding(10)
        .background(Theme.surface, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 14, style: .continuous).strokeBorder(Theme.hairline))
    }

    private func loadImage() async {
        do {
            let data = try await connection.sharedFile(session: sessionId, file: file.file)
            // Decoding a big photo is slow: off the main thread, at screen size.
            let img = await Task.detached { UIImage(data: data)?.preparingThumbnail(of: CGSize(width: 1200, height: 1200)) ?? UIImage(data: data) }.value
            if let img { image = img; failed = nil } else { failed = "Couldn't show this image." }
        } catch {
            failed = error.localizedDescription
        }
    }

    /// Quick Look needs a file with the right name: the cached copy, under its own name.
    private func open() {
        guard !opening else { return }
        opening = true
        openError = nil
        Task {
            defer { opening = false }
            do {
                let data = try await connection.sharedFile(session: sessionId, file: file.file)
                // The copy's folder is named after its id: plain characters only.
                let folder = String(file.file.filter { $0.isLetter || $0.isNumber || "_-".contains($0) }.prefix(80))
                let dir = FileManager.default.temporaryDirectory.appending(path: "shown")
                    .appending(path: folder.isEmpty ? "file" : folder)
                try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
                let name = (file.name as NSString).lastPathComponent
                let url = dir.appending(path: name.isEmpty || name == ".." ? "file" : name)
                if !FileManager.default.fileExists(atPath: url.path) { try data.write(to: url) }
                preview = url
            } catch {
                openError = error.localizedDescription
            }
        }
    }
}
