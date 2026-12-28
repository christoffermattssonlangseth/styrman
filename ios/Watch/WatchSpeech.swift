// Reading the agent's question or short reply aloud, when the watch setting is on.

import AVFoundation
import SwiftUI

enum WatchSettings {
    /// Read questions and short replies aloud (off unless turned on).
    static let speakKey = "watch.speakAloud"
}

@MainActor
final class WatchSpeech {
    static let shared = WatchSpeech()
    private let synth = AVSpeechSynthesizer()

    func say(_ text: String) {
        guard UserDefaults.standard.bool(forKey: WatchSettings.speakKey), !text.isEmpty else { return }
        synth.stopSpeaking(at: .immediate)
        synth.speak(AVSpeechUtterance(string: text))
    }

    func stop() { synth.stopSpeaking(at: .immediate) }
}
