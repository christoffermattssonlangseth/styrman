import Foundation
import Testing
@testable import Styrman

@MainActor
struct JobsTests {
    private let run = """
    {
      "id": "run123", "repo": "/work/harbor", "repo_name": "harbor",
      "job": "qc", "agent": "codex", "trigger": "watch", "outcome": "failed",
      "review": null, "needs_review": true, "reason": "checks failed: 3 failing",
      "started_ms": 1000, "finished_ms": 2000, "session": "s1",
      "branch": "styrman/job-qc", "base": "main", "base_commit": "abc",
      "commits": 1, "files_changed": 2, "insertions": 4, "deletions": 3,
      "summary": "Ran QC.", "checks": {"state": "failed", "summary": "3 failing"},
      "new_files": ["data/incoming/new.csv"]
    }
    """

    @Test func snapshotAndReviewDecode() throws {
        let json = """
        {"type":"jobs","jobs":[\(job(schedule: nil, watch: "data/incoming"))],
         "runs":[\(run)],"errors":[{"repo":"/work/lab","message":"Unknown key"}]}
        """
        guard case .jobs(let snapshot) = try decode(json) else {
            Issue.record("Expected jobs snapshot")
            return
        }
        #expect(snapshot.jobs.first?.triggerLabel == "When files land in data/incoming")
        #expect(snapshot.jobs.first?.nextRunMs == nil)
        #expect(snapshot.errors.first?.repo == "/work/lab")
        let first = try #require(snapshot.runs.first)
        #expect(first.rowTitle == "Job qc: failed, checks fail")
        #expect(first.needsReview && first.canShowDiff)
        #expect(first.session == "s1")
        #expect(first.filesChanged == 2)
        #expect(first.checks?.summary == "3 failing")
        #expect(first.newFiles == ["data/incoming/new.csv"])

        let approved = run.replacingOccurrences(of: "\"review\": null, \"needs_review\": true",
                                                with: "\"review\": \"approved\", \"needs_review\": false")
        guard case .jobRunReviewed(let reviewed, let message) = try decode(
            """
            {"type":"job_run_reviewed","run":\(approved),"message":"Your checkout has uncommitted changes"}
            """
        ) else {
            Issue.record("Expected review result")
            return
        }
        #expect(reviewed.reviewLabel == "Branch styrman/job-qc is ready to merge")
        #expect(reviewed.canShowDiff && !reviewed.needsReview)
        #expect(message == "Your checkout has uncommitted changes")
        let merged = approved.replacingOccurrences(of: "\"approved\"", with: "\"merged\"")
        let mergedRun = try JSONDecoder().decode(JobRun.self, from: Data(merged.utf8))
        #expect(mergedRun.reviewLabel == "Merged into main")
        #expect(!mergedRun.canShowDiff)
    }

    @Test func diffAndBriefDecode() throws {
        guard case .jobRunDiff(let diff) = try decode("""
        {"type":"job_run_diff","run":"run123","branch":"styrman/job-qc","base":"main",
         "stat":"2 files changed","diff":"diff --git a/a b/a","truncated":true}
        """), case .morningBrief(let brief) = try decode("""
        {"type":"morning_brief","brief":{"since_ms":0,"jobs":[\(run)]}}
        """), case .morningBrief(let oldBrief) = try decode("""
        {"type":"morning_brief","brief":{"since_ms":0}}
        """) else {
            Issue.record("Expected diff and briefs")
            return
        }
        #expect(diff.run == "run123")
        #expect(diff.diff == "diff --git a/a b/a")
        #expect(diff.stat == "2 files changed")
        #expect(diff.truncated)
        #expect(brief.jobs.first?.id == "run123")
        #expect(brief.headline == "1 job ran: 1 failed")
        #expect(!brief.isEmpty)
        #expect(oldBrief.jobs.isEmpty)
    }

    @Test(arguments: [
        ("daily 03:00", "Every night at 03:00"),
        ("daily 12:00", "Every day at 12:00"),
        ("weekdays 07:30", "Weekdays at 07:30"),
        ("weekends 10:00", "Weekends at 10:00"),
        ("mon,wed,fri 18:00", "Monday, Wednesday, Friday at 18:00"),
        ("hourly", "Every hour on the hour"),
        ("every 6h", "Every 6 hours from midnight")
    ])
    func scheduleWording(schedule: String, expected: String) throws {
        let info = try JSONDecoder().decode(JobInfo.self, from: Data(job(schedule: schedule).utf8))
        #expect(info.triggerLabel == expected)
    }

    @Test func requestsEncodeWithContractKeys() throws {
        let requests: [(ClientMsg, [String: String])] = [
            (.getJobs(), ["type": "get_jobs"]),
            (.getJobs(repo: "/work"), ["type": "get_jobs", "repo": "/work"]),
            (.runJobNow(repo: "/work", job: "qc"), ["type": "run_job_now", "repo": "/work", "job": "qc"]),
            (.approveJobRun(run: "r1"), ["type": "approve_job_run", "run": "r1"]),
            (.discardJobRun(run: "r1"), ["type": "discard_job_run", "run": "r1"]),
            (.getJobRunDiff(run: "r1"), ["type": "get_job_run_diff", "run": "r1"]),
            (.acceptJobsFile(repo: "/work", sha256: "9f2c"),
             ["type": "accept_jobs_file", "repo": "/work", "sha256": "9f2c"]),
            (.recheckJobRun(run: "r1"), ["type": "recheck_job_run", "run": "r1"])
        ]
        for (request, expected) in requests {
            let json = try JSONSerialization.jsonObject(with: JSONEncoder().encode(request)) as? [String: String]
            #expect(json == expected)
        }
        let pause = ClientMsg.pauseJob(repo: "/work", job: "qc", paused: false)
        let json = try JSONSerialization.jsonObject(with: JSONEncoder().encode(pause)) as? [String: Any]
        #expect(json?["paused"] as? Bool == false)
        #expect(json?["type"] as? String == "pause_job")
        #expect(json?["repo"] as? String == "/work")
        #expect(json?["job"] as? String == "qc")
    }

    @Test func aJobsFileWaitingToBeAcceptedDecodes() throws {
        let waiting = job(schedule: "daily 03:00").replacingOccurrences(
            of: "\"paused\":false}", with: "\"paused\":false,\"waiting_acceptance\":true}")
        let json = """
        {"type":"jobs","jobs":[\(waiting)],"runs":[],"errors":[],
         "pending":[{"repo":"/work/harbor","repo_name":"harbor","sha256":"9f2c","first":false,
           "changes":[{"job":"qc","kind":"changed","details":["agent: claude → codex"],
                       "prompt_diff":"  Run QC\\n+ Then push."},
                      {"job":"old","kind":"removed","details":[],"prompt_diff":null}]}]}
        """
        guard case .jobs(let snapshot) = try decode(json) else {
            Issue.record("Expected jobs snapshot")
            return
        }
        #expect(snapshot.jobs.first?.isWaitingAcceptance == true)
        let pending = try #require(snapshot.pending.first)
        #expect(pending.headline == "Jobs file changed in harbor")
        #expect(pending.sha256 == "9f2c")
        #expect(pending.changes.map(\.title) == ["Job qc changed", "Job old removed"])
        #expect(pending.changes.first?.details == ["agent: claude → codex"])
        #expect(pending.changes.first?.promptDiff == "  Run QC\n+ Then push.")
        #expect(pending.changes.last?.promptDiff == nil)
        // An older Mac sends neither.
        guard case .jobs(let old) = try decode(#"{"type":"jobs","jobs":[\#(job(schedule: "hourly"))],"runs":[],"errors":[]}"#) else {
            Issue.record("Expected jobs snapshot")
            return
        }
        #expect(old.pending.isEmpty)
        #expect(old.jobs.first?.isWaitingAcceptance == false)
    }

    @Test func aRunWaitingAtTheTrustQuestionIsInTheInbox() throws {
        let waiting = run.replacingOccurrences(of: "\"outcome\": \"failed\"", with: "\"outcome\": \"running\"")
            .replacingOccurrences(of: "\"review\": null, \"needs_review\": true",
                                  with: "\"review\": null, \"needs_review\": false, \"waiting\": \"Claude asks to trust the folder\"")
        let r = try JSONDecoder().decode(JobRun.self, from: Data(waiting.utf8))
        #expect(r.needsYou && !r.needsReview)
        #expect(r.rowTitle == "Job qc is waiting: Claude asks to trust the folder")
        let plain = try JSONDecoder().decode(JobRun.self, from: Data(run.utf8))
        #expect(plain.waiting == nil && plain.needsYou)
    }

    @Test func aRecheckedRunDecodes() throws {
        guard case .jobRunRechecked(let rechecked, let message) = try decode(
            """
            {"type":"job_run_rechecked","run":\(run),"message":"rechecked: failed, checks failed: 3 failing"}
            """
        ) else {
            Issue.record("Expected recheck result")
            return
        }
        #expect(rechecked.id == "run123")
        #expect(message.hasPrefix("rechecked:"))
    }

    @Test func olderDaemonDoesNotRaiseAnAlert() {
        let connection = DaemonConnection(local: DemoConnection())
        connection.receiveLocal(.error("unknown variant `get_jobs`", id: nil))
        #expect(!connection.jobsSupported)
        #expect(connection.lastError == nil)
    }

    private func decode(_ text: String) throws -> ServerMsg {
        try JSONDecoder().decode(ServerMsg.self, from: Data(text.utf8))
    }

    private func job(schedule: String?, watch: String? = nil) -> String {
        """
        {"repo":"/work/harbor","repo_name":"harbor","name":"qc","agent":"codex","prompt":"Run QC",
         "trigger":"\(watch == nil ? "schedule" : "watch")",
         "schedule":\(schedule.map { "\"\($0)\"" } ?? "null"),
         "watch":\(watch.map { "\"\($0)\"" } ?? "null"),"budget_minutes":60,"enabled":true,"paused":false}
        """
    }
}
