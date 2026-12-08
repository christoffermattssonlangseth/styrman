#if canImport(UIKit)
import UIKit

enum SampleContent {
    static func session(
        id: String,
        agent: String,
        cwd: String,
        name: String? = nil,
        title: String? = nil,
        status: String,
        createdMs: Int64,
        updatedMs: Int64,
        lastSeq: UInt64,
        helperOf: String? = nil,
        preview: String? = nil,
        activity: String? = nil,
        acceptsPrompts: Bool? = nil,
        terminal: Bool = false
    ) -> SessionSummary {
        var obj: [String: Any] = [
            "id": id,
            "agent": agent,
            "native_id": "native-\(id)",
            "cwd": cwd,
            "shared": true,
            "status": status,
            "created_ms": createdMs,
            "updated_ms": updatedMs,
            "last_seq": lastSeq,
            "accepts_prompts": acceptsPrompts ?? (status != "done" && status != "error"),
            "in_terminal_wrapper": terminal
        ]
        if let name { obj["name"] = name }
        if let title { obj["title"] = title }
        if let helperOf { obj["helper_of"] = helperOf }
        if let preview { obj["preview"] = preview }
        if let activity { obj["activity"] = activity }
        let data = try! JSONSerialization.data(withJSONObject: obj)
        return try! JSONDecoder().decode(SessionSummary.self, from: data)
    }

    static func spot(seed: Int, isContext: Bool) -> UIImage {
        let dim = 32
        var rgba = [UInt8](repeating: 0, count: dim * dim * 4)
        // Channel tint: At488 green, Cy3 warm amber, At647 magenta, DAPI blue.
        let palette: [(Double, Double, Double)] = [
            (0.20, 0.96, 0.45),
            (1.00, 0.68, 0.22),
            (0.95, 0.32, 0.85),
            (0.35, 0.65, 1.00),
        ]
        let (cr, cg, cb) = palette[seed % palette.count]

        // Deterministic spot center slightly offset from middle.
        let cx = 15.5 + Double((seed * 7) % 5 - 2) * 0.6
        let cy = 15.5 + Double((seed * 11) % 5 - 2) * 0.6
        let sigma = isContext ? 2.1 : (seed % 3 == 0 ? 4.4 : 2.9)

        for y in 0..<dim {
            for x in 0..<dim {
                // Deterministic pseudo-noise background.
                let h = UInt32(truncatingIfNeeded: (x &* 374761393) &+ (y &* 668265263) &+ (seed &* 1442695041))
                let mixed = (h ^ (h >> 13)) &* 1274126177
                let noise = Double(mixed & 0xFF) / 255.0 * 0.12 + 0.03

                let dx = Double(x) - cx
                let dy = Double(y) - cy
                let dist2 = dx * dx + dy * dy
                var intensity = noise + exp(-dist2 / (2.0 * sigma * sigma)) * 0.92

                if isContext {
                    // Add a couple of neighbouring spots + subtle cell boundary.
                    let n1 = pow(Double(x) - 7.0, 2) + pow(Double(y) - 9.0, 2)
                    let n2 = pow(Double(x) - 24.0, 2) + pow(Double(y) - 22.0, 2)
                    intensity += exp(-n1 / 6.0) * 0.65 + exp(-n2 / 7.0) * 0.55
                    let cellR = sqrt(pow(Double(x) - 16.0, 2) + pow(Double(y) - 16.0, 2))
                    if abs(cellR - 12.5) < 0.7 { intensity += 0.16 }
                }

                let clamped = min(max(intensity, 0), 1)
                let idx = (y * dim + x) * 4
                let r = UInt8(min(255, Int((clamped * cr + clamped * clamped * 0.35) * 255)))
                let g = UInt8(min(255, Int((clamped * cg + clamped * clamped * 0.35) * 255)))
                let b = UInt8(min(255, Int((clamped * cb + clamped * clamped * 0.35) * 255)))
                rgba[idx] = r
                rgba[idx + 1] = g
                rgba[idx + 2] = b
                rgba[idx + 3] = 255
            }
        }

        // In context view, draw a 1px white target reticle around the center spot.
        if isContext {
            for p in 11...20 {
                for (rx, ry) in [(p, 11), (p, 20), (11, p), (20, p)] {
                    let idx = (ry * dim + rx) * 4
                    rgba[idx] = 230
                    rgba[idx + 1] = 230
                    rgba[idx + 2] = 230
                    rgba[idx + 3] = 255
                }
            }
        }

        let colorSpace = CGColorSpaceCreateDeviceRGB()
        let bitmapInfo = CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue)
        guard let provider = CGDataProvider(data: Data(rgba) as CFData),
              let cg = CGImage(
                width: dim,
                height: dim,
                bitsPerComponent: 8,
                bitsPerPixel: 32,
                bytesPerRow: dim * 4,
                space: colorSpace,
                bitmapInfo: bitmapInfo,
                provider: provider,
                decode: nil,
                shouldInterpolate: false,
                intent: .defaultIntent
              ) else {
            return UIImage()
        }
        return UIImage(cgImage: cg)
    }

}
#endif
