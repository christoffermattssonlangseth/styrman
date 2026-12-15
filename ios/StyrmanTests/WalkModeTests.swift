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

    @Test func whileTheAgentWorksOnlyCommandsCountAndOtherTalkIsDropped() {
        var loop = WalkLoop()
        #expect(loop.listen(at: t0, commandsOnly: true) == [.cue(.listening), .listen])
        loop.heard("so what do you think about lunch", at: t0 + 1)
        // Not a command: dropped (never sent) and it keeps listening.
        #expect(loop.tick(at: t0 + 1 + WalkLoop.silence) == [.stopListening, .discard, .listen])
        #expect(loop.phase == .listening)
        loop.heard("stop", at: t0 + 5)
        #expect(loop.tick(at: t0 + 5 + WalkLoop.silence) == [.stopListening, .discard, .interrupt])
        // Giving up after a long silence is quiet while the agent works.
        var quiet = WalkLoop()
        _ = quiet.listen(at: t0, commandsOnly: true)
        #expect(quiet.tick(at: t0 + WalkLoop.noSpeech) == [.stopListening])
        // A finished turn's reply is answered with a prompt again.
        _ = quiet.turnEnded(reply: "Done.")
        _ = quiet.readingEnded(at: t0 + 40)
        #expect(!quiet.commandsOnly)
        quiet.heard("now add tests", at: t0 + 41)
        #expect(quiet.tick(at: t0 + 41 + WalkLoop.silence) == [.stopListening, .cue(.sent), .send])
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

    @Test func commandsMatchWholeEnglishAndSwedishUtterances() {
        let examples: [(WalkCommand, [String])] = [
            (.stop, ["stop", "Stopp!"]),
            (.readAgain, ["read again", "repeat", "again", "läs igen", "igen"]),
            (.next, ["next", " Nästa? "]),
            (.approve, ["approve", "allow", " YES,  APPROVE! ", "godkänn"]),
            (.deny, ["deny", "reject", " NEKA. "]),
            (.cancel, ["cancel", "avbryt"])
        ]
        for (command, phrases) in examples {
            for phrase in phrases { #expect(WalkCommand.parse(phrase) == command) }
        }
        for phrase in ["stop using tabs in this file", "approve 2", "what's next?", "do not deny"] {
            #expect(WalkCommand.parse(phrase) == nil)
        }
    }

    @Test func commandsDoNotSendPrompts() {
        let cases: [(String, WalkLoop.Effect)] = [
            ("Stopp!", .interrupt), ("Läs igen.", .readAgain), ("Nästa.", .next)
        ]
        for (phrase, effect) in cases {
            var loop = listening()
            loop.heard(phrase, at: t0 + 1)
            #expect(loop.tick(at: t0 + 3) == [.stopListening, .discard, effect])
        }

        var loop = listening()
        loop.heard("stop using tabs in this file", at: t0 + 1)
        #expect(loop.tick(at: t0 + 3) == [.stopListening, .cue(.sent), .send])
    }

    private let approval = WalkLoop.Approval(request: "request-1", title: "run tests", options: [
        .init(id: "always", kind: .allowAlways, label: "Always allow"),
        .init(id: "never", kind: .rejectAlways, label: "Always reject"),
        .init(id: "allow", kind: .allowOnce, label: "Allow once"),
        .init(id: "deny", kind: .rejectOnce, label: "Reject once")
    ])

    @Test func approveAndDenyRequireTheSettingAndAnOpenApproval() {
        for phrase in ["approve", "deny"] {
            var off = listening()
            off.heard(phrase, at: t0 + 1)
            #expect(off.tick(at: t0 + 3, approval: approval) == [
                .stopListening, .discard, .speak("Approving by voice is off in Settings.")
            ])

            var noRequest = listening()
            noRequest.heard(phrase, at: t0 + 1)
            #expect(noRequest.tick(at: t0 + 3, voiceApprovalOn: true) == [
                .stopListening, .discard, .speak("No approval can be answered by voice right now.")
            ])
        }
    }

    @Test func readBackPrecedesTheCancellationWindowAndUsesOnlyOneTimeOptions() {
        for (phrase, verb, option) in [("Godkänn.", "Approving", "allow"), ("Neka.", "Denying", "deny")] {
            var loop = listening()
            loop.heard(phrase, at: t0 + 1)
            #expect(loop.tick(at: t0 + 3, approval: approval, voiceApprovalOn: true) == [
                .stopListening, .discard, .readBack("\(verb): run tests. Say cancel to stop.")
            ])
            #expect(loop.tick(at: t0 + 6, approval: approval, voiceApprovalOn: true).isEmpty)
            #expect(loop.readingEnded(at: t0 + 6, completed: true) == [.cue(.listening), .listenForCancellation])
            #expect(loop.tick(at: t0 + 9, approval: approval, voiceApprovalOn: true).isEmpty, "microphone is still starting")
            loop.microphoneReady(at: t0 + 9)
            #expect(loop.tick(at: t0 + 10.9, approval: approval, voiceApprovalOn: true).isEmpty)
            let answer = WalkLoop.Answer(request: approval.request, title: approval.title,
                                         option: approval.options.first { $0.id == option }!)
            #expect(loop.tick(at: t0 + 11, approval: approval, voiceApprovalOn: true) == [
                .stopListening, .resolve(answer)
            ])
            #expect(loop.tick(at: t0 + 12, approval: approval, voiceApprovalOn: true).isEmpty)
        }
    }

    @Test func permanentOptionsAloneRequireTheScreen() {
        let permanentOnly = WalkLoop.Approval(request: approval.request, title: approval.title,
                                               options: Array(approval.options.prefix(2)))
        for phrase in ["approve", "deny"] {
            var loop = listening()
            loop.heard(phrase, at: t0 + 1)
            #expect(loop.tick(at: t0 + 3, approval: permanentOnly, voiceApprovalOn: true) == [
                .stopListening, .discard, .speak("Use the screen to answer this request.")
            ])
        }
    }

    @Test func sayingCancelWithinTheWindowAbortsTheAnswer() {
        var loop = readingBackApproval()
        _ = loop.readingEnded(at: t0 + 5, completed: true)
        loop.microphoneReady(at: t0 + 5)
        loop.heard("Cancel!", at: t0 + 6.9)
        #expect(loop.tick(at: t0 + 7, approval: approval, voiceApprovalOn: true) == [
            .stopListening, .cue(.cancelled), .speak("Cancelled.")
        ])
        #expect(loop.tick(at: t0 + 10, approval: approval, voiceApprovalOn: true).isEmpty)
    }

    @Test func anInterruptedReadBackOrMicrophoneEndsTheConfirmation() {
        var interrupted = readingBackApproval()
        #expect(interrupted.readingEnded(at: t0 + 4, completed: false) == [
            .stopSpeaking, .cue(.cancelled), .speak("Cancelled.")
        ])
        var micStopped = readingBackApproval()
        _ = micStopped.readingEnded(at: t0 + 5, completed: true)
        micStopped.microphoneReady(at: t0 + 5)
        #expect(micStopped.listeningEnded(at: t0 + 6, approval: approval, voiceApprovalOn: true) == [
            .stopListening, .cue(.cancelled), .speak("Cancelled.")
        ])
    }

    @Test func closingOrReplacingTheRequestOrTurningTheSettingOffAbortsTheAnswer() {
        let replacement = WalkLoop.Approval(request: "request-2", title: approval.title, options: approval.options)
        let cases: [(WalkLoop.Approval?, Bool)] = [(nil, true), (replacement, true), (approval, false)]
        for (current, enabled) in cases {
            var loop = readingBackApproval()
            _ = loop.readingEnded(at: t0 + 5, completed: true)
            loop.microphoneReady(at: t0 + 5)
            #expect(loop.tick(at: t0 + 7, approval: current, voiceApprovalOn: enabled) == [
                .stopListening, .cue(.cancelled), .speak("Cancelled.")
            ])
        }
    }

    private func readingBackApproval() -> WalkLoop {
        var loop = listening()
        loop.heard("approve", at: t0 + 1)
        _ = loop.tick(at: t0 + 3, approval: approval, voiceApprovalOn: true)
        return loop
    }

    @Test func dictationEndingByItselfSendsWhatWasSaid() {
        var loop = listening()
        loop.heard("Commit it", at: t0 + 1)
        #expect(loop.listeningEnded(at: t0 + 1.2) == [.stopListening, .cue(.sent), .send])

        var quiet = listening()
        #expect(quiet.listeningEnded(at: t0 + 1).isEmpty)
        #expect(quiet.phase == .idle)
    }

    @Test func approvalsCanBeReadWithoutListeningForAnAnswer() {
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
