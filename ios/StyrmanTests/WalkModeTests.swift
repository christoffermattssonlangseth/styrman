import AVFoundation
import Foundation
import Testing
@testable import Styrman

@Suite struct WalkModeTests {
    let t0 = Date(timeIntervalSince1970: 1_000)

    /// A loop that has read a reply and is now listening (since t0).
    func listening() -> WalkLoop {
        var loop = WalkLoop()
        _ = loop.turnEnded(reply: "Done, the tests pass.")
        _ = loop.readingEnded(at: t0)
        return loop
    }

    @Test func onlyHeadphonesCount() {
        #expect(Headphones.among([.bluetoothA2DP]))
        #expect(Headphones.among([.bluetoothHFP]))
        #expect(Headphones.among([.headphones]))
        #expect(!Headphones.among([.builtInSpeaker]))
        #expect(!Headphones.among([.builtInReceiver]))
        #expect(!Headphones.among([.carAudio]))
        #expect(!Headphones.among([]))
    }

    @Test func aFinishedTurnIsReadThenListenedTo() {
        var loop = WalkLoop()
        #expect(loop.turnEnded(reply: "All done.") == [.speak("All done.")])
        #expect(loop.phase == .reading)
        #expect(loop.readingEnded(at: t0) == [.cue(.listening), .listen])
        #expect(loop.phase == .listening)
    }

    @Test func aPauseAfterWordsSendsThem() {
        var loop = listening()
        loop.heard("Run the", at: t0 + 1)
        loop.heard("Run the tests", at: t0 + 2)
        #expect(loop.tick(at: t0 + 3.5).isEmpty, "still within the pause")
        #expect(loop.tick(at: t0 + 4) == [.stopListening, .cue(.sent), .send])
        #expect(loop.phase == .sending)
        loop.sent()
        #expect(loop.phase == .idle)
    }

    @Test func newWordsRestartThePause() {
        var loop = listening()
        loop.heard("Run", at: t0 + 1)
        loop.heard("Run the tests", at: t0 + 2.5)
        #expect(loop.tick(at: t0 + 3.5).isEmpty)
        #expect(loop.tick(at: t0 + 4.5) == [.stopListening, .cue(.sent), .send])
    }

    @Test func nothingIsSentBeforeAnythingIsSaid() {
        var loop = listening()
        loop.heard("  ", at: t0 + 1)
        #expect(loop.tick(at: t0 + 10).isEmpty)
        // A long silence gives up, without sending.
        #expect(loop.tick(at: t0 + WalkLoop.noSpeech) == [.stopListening, .cue(.cancelled)])
        #expect(loop.phase == .idle)
    }

    @Test func cancelDropsTheMessageAndListensAgain() {
        var loop = listening()
        loop.heard("Cancel.", at: t0 + 1)
        let effects = loop.tick(at: t0 + 3)
        #expect(effects == [.stopListening, .discard, .cue(.cancelled), .speak("Cancelled.")])
        #expect(!effects.contains(.send))
        #expect(loop.phase == .reading)
        #expect(loop.readingEnded(at: t0 + 4) == [.cue(.listening), .listen])
    }

    @Test func cancelOnlyCountsOnItsOwn() {
        #expect(WalkLoop.isCancel("Cancel"))
        #expect(WalkLoop.isCancel(" cancel that! "))
        #expect(WalkLoop.isCancel("Never mind."))
        #expect(!WalkLoop.isCancel("Cancel the build and run the tests"))
        #expect(!WalkLoop.isCancel("Don't cancel it"))
    }

    @Test func dictationEndingByItselfSendsWhatWasSaid() {
        var loop = listening()
        loop.heard("Commit it", at: t0 + 1)
        #expect(loop.listeningEnded(at: t0 + 1.2) == [.stopListening, .cue(.sent), .send])

        var quiet = listening()
        #expect(quiet.listeningEnded(at: t0 + 1).isEmpty)
        #expect(quiet.phase == .idle)
    }

    @Test func approvalsAreReadButNeverAnsweredOrSent() {
        var loop = WalkLoop()
        let spoken = WalkLoop.approvalText(agent: "Claude", tool: .execute, title: "npm test")
        #expect(spoken == "Claude wants to run: npm test. Approve it on the screen.")
        #expect(loop.approvalNeeded(spoken) == [.speak(spoken)])
        // No listening after it: the answer is a tap.
        #expect(loop.readingEnded(at: t0).isEmpty)
        #expect(loop.phase == .idle)
        loop.heard("yes approve it", at: t0 + 1)
        #expect(loop.tick(at: t0 + 10).isEmpty)
        #expect(loop.listeningEnded(at: t0 + 10).isEmpty)
    }

    @Test func anApprovalWhileDictatingStopsWithoutSending() {
        var loop = listening()
        loop.heard("and then deploy", at: t0 + 1)
        let effects = loop.approvalNeeded("Claude wants to run: rm -rf build. Approve it on the screen.")
        #expect(effects.first == .stopListening)
        #expect(!effects.contains(.send))
        #expect(loop.tick(at: t0 + 10).isEmpty)
        #expect(loop.readingEnded(at: t0 + 11).isEmpty)
    }

    @Test func approvalTextSaysWhatAndWhere() {
        #expect(WalkLoop.approvalText(agent: "Codex", tool: .edit, title: "Edit App.swift")
                == "Codex needs your approval: Edit App.swift. Approve it on the screen.")
        #expect(WalkLoop.approvalText(agent: "Claude", tool: .other, title: "", question: "Which database?")
                == "Claude asks: Which database? Answer it on the screen.")
        #expect(WalkLoop.approvalText(agent: "agy", tool: .other, title: "", inTerminal: true).contains("terminal"))
        let long = WalkLoop.approvalText(agent: "Claude", tool: .execute, title: String(repeating: "x", count: 500))
        #expect(long.count < 260)
    }

    @Test func takingOverStopsTheLoopForThatMessage() {
        var loop = listening()
        loop.heard("Rename the", at: t0 + 1)
        #expect(loop.takeOver() == [.stopListening])
        #expect(loop.phase == .idle)
        // Whatever recognition still delivers, nothing is sent by itself.
        loop.heard("Rename the function", at: t0 + 2)
        #expect(loop.tick(at: t0 + 10).isEmpty)
        // The next turn starts the loop again.
        #expect(loop.turnEnded(reply: "Renamed.") == [.speak("Renamed.")])
    }

    @Test func takingOverWhileReadingStopsTheVoice() {
        var loop = WalkLoop()
        _ = loop.turnEnded(reply: "Long reply")
        #expect(loop.takeOver() == [.stopSpeaking])
        #expect(loop.readingEnded(at: t0).isEmpty, "no listening after a takeover")
    }

    @Test func aNewTurnWhileListeningStopsDictationFirst() {
        var loop = listening()
        #expect(loop.turnEnded(reply: "Another reply") == [.stopListening, .speak("Another reply")])
    }

    @Test func theAgentStartingStopsAnEmptyListen() {
        var loop = listening()
        #expect(loop.agentStarted() == [.stopListening])
        #expect(loop.phase == .idle)

        var talking = listening()
        talking.heard("wait", at: t0 + 1)
        #expect(talking.agentStarted().isEmpty, "what you're saying isn't cut off")
    }

    @Test func turningOffStopsWhateverIsGoingOn() {
        var reading = WalkLoop()
        _ = reading.turnEnded(reply: "Hi")
        #expect(reading.stop() == [.stopSpeaking])
        var loop = listening()
        #expect(loop.stop() == [.stopListening])
        #expect(loop.phase == .idle)
        var idle = WalkLoop()
        #expect(idle.stop().isEmpty)
    }
}
