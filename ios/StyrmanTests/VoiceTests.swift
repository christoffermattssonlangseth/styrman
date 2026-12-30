import AVFoundation
import os
import Speech
import Testing
@testable import Styrman

@Suite struct VoiceTests {
    @Test func aSlowListIsMadeOnceUntilForgottenOrAskedForUnderAnotherKey() {
        let loads = OSAllocatedUnfairLock(initialState: 0)
        let list = KeptList<Int> { loads.withLock { $0 += 1; return [$0] } }
        #expect(list.items(for: "en_US") == [1])
        #expect(list.items(for: "en_US") == [1])
        #expect(list.items(for: "sv_SE") == [2])
        list.forget()
        #expect(list.items(for: "sv_SE") == [3])
        #expect(loads.withLock { $0 } == 3)
    }

    @Test func repliesAreCleanedUpForListening() {
        let reply = """
        ## Done

        I fixed **the bug** in `parse_args` — see [the docs](https://example.com/x).

        ```rust
        fn main() {}
        ```

        - first
        - second
        """
        let spoken = SpeechText.clean(reply)
        #expect(spoken.contains("Done"))
        #expect(spoken.contains("I fixed the bug in parse_args"))
        #expect(spoken.contains("see the docs"))
        #expect(spoken.contains("(code block)"))
        #expect(!spoken.contains("fn main"))
        #expect(!spoken.contains("#"))
        #expect(!spoken.contains("**"))
        #expect(!spoken.contains("`"))
        #expect(!spoken.contains("https://"))
        #expect(spoken.contains("first\nsecond"))
    }

    @Test func pathsAndSymbolsReadNaturally() {
        #expect(SpeechText.clean("I changed crates/styr/src/pty.rs -> it builds") == "I changed pty.rs to it builds")
        #expect(SpeechText.clean("Done ✅ e.g. this") == "Done for example this")
        #expect(SpeechText.paragraphs("First.\n\n- one\n- two") == ["First.", "- one", "- two"])
    }

    @Test func bareLinksAreNotReadOut() {
        #expect(SpeechText.clean("Open https://github.com/a/b/pull/12 now") == "Open a link now")
    }

    @Test @MainActor func agentsGetDifferentVoicesWhenTheDeviceHasThem() {
        let ids = VoiceChoice.agents.compactMap { VoiceChoice.voice(for: $0)?.identifier }
        let available = VoiceChoice.available().count
        if available >= 3 {
            #expect(Set(ids).count == 3, "three distinct voices from \(available)")
        }

    }

    @Test func premiumVoicesAreUsedBeforeAnyOther() {
        let all = VoiceChoice.available()
        let ordered = VoiceChoice.interleavedByGender(all)
        // Never a lower-quality voice ahead of a better one.
        let qualities = ordered.map(\.quality.rawValue)
        #expect(qualities == qualities.sorted(by: >))
        #expect(Set(ordered.map(\.identifier)) == Set(all.map(\.identifier)))
    }

    @Test func aChosenVoiceWins() throws {
        let voices = VoiceChoice.available()
        try #require(!voices.isEmpty)
        let pick = voices.last!.identifier
        VoiceChoice.choose(pick, for: .codex)
        defer { VoiceChoice.choose(nil, for: .codex) }
        #expect(VoiceChoice.voice(for: .codex)?.identifier == pick)
    }
}

/// iOS calls the speech callbacks on its own threads; they must not assume the main actor
/// (that crashed the app when tapping the mic).
@Suite struct DictationThreadingTests {
    @Test func callbacksRunOffTheMainThread() async throws {
        let request = SFSpeechAudioBufferRecognitionRequest()
        let tap = Dictation.tap(feeding: request)
        let handler = Dictation.results { _, _ in }
        let format = try #require(AVAudioFormat(standardFormatWithSampleRate: 16_000, channels: 1))
        let buffer = try #require(AVAudioPCMBuffer(pcmFormat: format, frameCapacity: 160))
        buffer.frameLength = 160
        await withCheckedContinuation { (done: CheckedContinuation<Void, Never>) in
            DispatchQueue.global().async {
                tap(buffer, AVAudioTime(sampleTime: 0, atRate: 16_000))
                handler(nil, nil)
                done.resume()
            }
        }
    }
}

/// The permission answer comes back on a TCC thread (that's where the mic crashed).
@Suite struct DictationPermissionThreadingTests {
    @Test @MainActor func permissionAnswerFromABackgroundThread() async {
        // Called from the main actor, like the mic button; iOS answers elsewhere.
        let granted = await Dictation.speechAuthorized { reply in
            DispatchQueue.global().async { reply(.authorized) }
        }
        #expect(granted)
        let denied = await Dictation.speechAuthorized { reply in
            Thread.detachNewThread { reply(.denied) }
        }
        #expect(!denied)
    }
}

@Suite struct MacVoiceChunkTests {
    @Test func chunksStartShortAndStayUnderTheLimit() {
        let paragraphs = (1...40).map { "Paragraph \($0) says something reasonably long about the change it made." }
        let chunks = MacVoice.chunks(paragraphs, first: 250, limit: 1_000)
        #expect(chunks.first!.count <= 250, "reading starts quickly")
        #expect(chunks.allSatisfy { $0.count <= 1_000 })
        #expect(chunks.joined(separator: "\n") == paragraphs.joined(separator: "\n"), "nothing lost or reordered")
        #expect(chunks.count < paragraphs.count, "paragraphs share requests")
    }

    @Test func aLongParagraphIsSplitAtSentencesWithoutLineBreaks() {
        let long = Array(repeating: "This sentence is here to fill space.", count: 50).joined(separator: " ")
        let chunks = MacVoice.chunks([long], first: 200, limit: 600)
        #expect(chunks.first!.count <= 200)
        #expect(chunks.allSatisfy { $0.count <= 600 })
        #expect(chunks.joined(separator: " ") == long, "sentences of one paragraph are joined by spaces")
        #expect(!chunks.contains { $0.contains("\n") }, "no pause inside a paragraph")
    }

    @Test func onlyEnglishGoesToTheMac() {
        #expect(MacVoice.readsLanguage(of: "I fixed the failing test and pushed the branch."))
        #expect(!MacVoice.readsLanguage(of: "Jag har fixat testet som misslyckades och pushat grenen till GitHub."))
    }
}
