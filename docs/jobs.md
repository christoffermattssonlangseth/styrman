# Recurring jobs

A **job** is a standing order for an agent: *"every night: update deps, run the tests, fix what
broke"*, or *"when new files land in `data/incoming`, run QC on them"*. styrd starts each run by
itself, in a git worktree of its own (never your checkout), as a normal shared session you can
open from the phone. A run ends as a change you **approve** onto a branch or **discard**. Nothing
ever pushes or merges by itself.

This file is the contract for the daemon, the CLI and the apps.

## The file: `.styrman/jobs.toml`

In the repository's top folder, next to `.styrman/checks.toml`. It's read strictly: an unknown
key, a missing one or a value of the wrong kind is an error naming the line, so a typo never
silently does nothing.

```toml
# Every night at 03:00: dependencies up to date, tests green.
[[job]]
name = "deps"                  # letters, digits, - and _; unique in the file
agent = "claude"               # claude | codex | agy
schedule = "daily 03:00"       # local time
budget = 45                    # minutes (default 60); "90m" and "2h" work too
prompt = """
Update the dependencies to their latest compatible versions, run the tests,
and fix what broke. Keep each upgrade a separate commit.
"""

# New data files: check them.
[[job]]
name = "qc"
agent = "codex"
watch = "data/incoming"        # a folder inside the repo
min_gap = "30m"                # at most one run per 30 minutes (the default)
base = "main"                  # the branch to start from and approve onto
prompt = "Run QC on the new files with scripts/qc.py and write a short report to reports/."
enabled = true                 # false: kept in the file, never runs
```

Keys of a `[[job]]`:

| key | | |
|---|---|---|
| `name` | required | `[A-Za-z0-9_-]`, 1–40 characters, unique in the file. |
| `agent` | required | `claude`, `codex` or `agy`. |
| `prompt` | required | The instructions. `"…"`, `'…'`, `"""…"""` or `'''…'''`. |
| `schedule` | one of these two | When it runs, local time (below). |
| `watch` | | A folder inside the repo, relative to its top. Runs when new or changed files there settle. |
| `min_gap` | optional | Watch jobs only: at most one run per this long. Default `"30m"`. Minutes as a number, or `"45m"`, `"2h"`. |
| `base` | optional | Branch to start from and approve onto. Default: the branch your checkout is on when the run starts. |
| `budget` | optional | Most minutes the agent may work. Default 60, at most 720. |
| `enabled` | optional | Default `true`. |

Nothing else is accepted (also no other sections). The supported TOML is: `[[job]]` headers,
`key = value`, comments, strings (basic, literal and both multi-line kinds), integers and booleans.

### Schedules

Readable, in the machine's local time zone:

| text | fires |
|---|---|
| `daily 03:00` | every day at 03:00 |
| `weekdays 07:30` | Monday to Friday at 07:30 |
| `weekends 10:00` | Saturday and Sunday at 10:00 |
| `mon,wed,fri 18:00` | those days (`mon` `tue` `wed` `thu` `fri` `sat` `sun`) |
| `hourly` | every hour on the hour |
| `every 6h` | every 6 hours from local midnight (00:00, 06:00, 12:00, 18:00); N divides 24 |

Daylight saving: a time that doesn't exist that day (02:30 when clocks spring forward) fires as
far past the jump as it was meant to be (03:30), once; a time that happens twice (fall back)
fires once, the first time. `every 6h` and `hourly` keep to the local clock's hours.

### Watch folders

styrd looks at the folder (and its subfolders, hidden files and `.git` left out) every 15 s.
When files are new or changed since the last run, it waits until nothing has changed for
60 s (*settled*), and no sooner than `min_gap` after the previous run of the job, then starts a
run and tells the agent which files are new or changed (paths relative to the repo, at most
200 listed). The first look at a folder only takes stock: files already there don't fire.
Deleted files don't fire. Files that land while the job is paused or disabled are taken as
seen. When a run can't start (the previous one is waiting for review, the agent is near its
limit), the files wait and one `skipped` run records why; the job runs once it can. The files
are read from your checkout (a new data file usually isn't
committed, so it isn't in the run's worktree): the prompt gives their full paths.

## A run

1. **Start.** At the time (or when the watch fires, or `styr jobs run`), styrd:
   - skips the run (recorded as `skipped`, with why) if the job's agent is near its limit
     (its 5-hour or weekly window over 90% used, or it said it's out), if a previous run of the
     job is still running, or if one is still waiting for review. It never switches agents;
   - resolves `base` to a commit, makes branch `styrman/job-<name>-<yyyymmdd-hhmm>` (local
     time; `-2`, `-3`… if taken) and a worktree for it inside the repository's git folder
     (`.git/styrman-jobs/<run id>`), like *Continue on another Mac* does: your checkout and its
     branch are never touched;
   - starts the agent there as a normal shared session called `job · <name>` (it shows in the
     app, approvals go to you as usual, and you can open it and talk to it). The prompt is the
     job's prompt, the new files for a watch job, and a footer: it's an unattended job, commit
     the work on this branch, say clearly at the end what you did, and if nothing needs doing
     say so and change nothing.
2. **End.** The run ends when the agent's turn ends (it's idle), when its session ends, or at the
   budget (styrd stops the turn). Work left uncommitted is committed on the branch by styrd
   ("Uncommitted work left by job <name>"). If the branch has commits, styrd runs the project's
   checks (`.styrman/checks.toml` or the guessed tests, see the guide's *Done, checked*) in the
   worktree and records the verdict. (Turn-end checks don't run separately for a job session.)
3. **Outcome.**
   - `no_change`: no commits and no failure. The worktree and branch are removed and the
     agent's session is ended. Nothing to review, no push.
   - `ready`: commits ahead of base, checks pass (or there are none to run). Waits for you.
   - `failed`: the agent's turn failed, its session ended early, the budget ran out, the run
     couldn't start, or the checks failed. Still reviewable when it left commits.
   - `skipped`: didn't start (why is in `reason`).
   - `running`: still going.
   A run that ends `ready` or `failed` sends one push ("Job ready: deps"), and is an Inbox item
   until it's reviewed. `no_change` and `skipped` are quiet.
4. **Review** (a `ready` or `failed` run with a branch, not reviewed yet):
   - **Approve**: if your checkout is on the base branch with no uncommitted changes to tracked
     files, styrd fast-forwards it to the run's branch (`git merge --ff-only`) and deletes the
     run's branch: review `merged`. Otherwise (another branch checked out, uncommitted changes,
     or the base moved on so it can't fast-forward) it keeps the branch and says *"branch
     styrman/job-deps-20261209-0300 is ready to merge"*: review `approved`. Never pushes.
   - **Discard**: removes the worktree and deletes the branch: review `discarded`.
   Either way the run's worktree goes, and its session is ended if it's still running.

History: every run is kept (also skipped ones), the latest 30 per job; older ones are dropped
(never one that is running or waiting for review).

Restarts and sleep:
- A daemon restart picks up running runs: an agent still working is waited for (within what's
  left of its budget); one that went idle meanwhile is finished now; one whose session is gone
  is finished as `failed` ("the session was lost while Styrman restarted"), reviewable if it
  left commits.
- A scheduled time missed while the Mac slept or styrd was off runs once on wake when it's
  less than 6 hours late (trigger `wake`), else it's recorded as `skipped` ("skipped: missed while the Mac was
  asleep (03:00)"). Several missed times make one run.
- A new job (or one added to a file styrd hadn't seen) waits for its next time; it doesn't
  catch up on the past.

How styrd finds jobs: any repository where you ran a `styr jobs` command, and the repositories
of your shared sessions (looked up every few minutes). The file is read again when it changes.

Pause: `styr jobs pause <name>` (or the app) stops a job's schedule and watch until resumed;
it's styrd's state, not the file's. A paused or disabled job can still be run by hand.

## Team mode

A job's session is a normal session in the repository's workspace: the workspace's approval
rules apply to it like to any other, and its owner is the person who ran it by hand, else the
machine's owner. Everyone who can see the repository's workspace sees its jobs and runs (owners
see all); only owners and approvers (of that workspace) may run, pause, approve or discard.

## CLI

```
styr jobs                    this repo's jobs: trigger, next run, last outcome
styr jobs check              validate .styrman/jobs.toml; the next 3 times each job fires
styr jobs new                write a commented example .styrman/jobs.toml (if there's none)
styr jobs run <name>         run it now
styr jobs pause <name>       stop its schedule/watch (resume <name> to start again)
styr jobs history [name]     the runs, newest first
styr jobs show <run>         a run: outcome, summary, diff stat, checks verdict
styr jobs approve <run>      fast-forward the base to it, or keep its branch
styr jobs discard <run>      remove its worktree and branch
```

`<run>` is a run id or a unique start of one (4+ characters), as `styr jobs history` prints.

## Phone protocol

Over the WebSocket, like everything else (`ClientMsg` / `ServerMsg` in
`crates/styr-core/src/phone.rs`, JSON, `type` in snake_case). Every message is checked against
team-mode permissions as described above; a refusal is the usual `error`.

### Shapes

`JobInfo`, a job as the file says plus styrd's state:

```json
{
  "repo": "/Users/me/work/harbor",
  "repo_name": "harbor",
  "name": "deps",
  "agent": "claude",
  "prompt": "Update the dependencies …",
  "trigger": "schedule",
  "schedule": "daily 03:00",
  "watch": null,
  "min_gap_minutes": null,
  "base": null,
  "budget_minutes": 45,
  "enabled": true,
  "paused": false,
  "next_run_ms": 1765245600000,
  "last_outcome": "ready",
  "last_run_ms": 1765159200000
}
```

- `trigger`: `schedule` | `watch`. `schedule` is set for a scheduled job, `watch` and
  `min_gap_minutes` for a watch job; the others are `null`.
- `next_run_ms`: the next scheduled time; `null` for watch jobs and for paused or disabled jobs.
- `last_outcome`, `last_run_ms`: the newest run's, or `null`.

`JobRun`:

```json
{
  "id": "01JEXAMPLE0000000000000000",
  "repo": "/Users/me/work/harbor",
  "repo_name": "harbor",
  "job": "deps",
  "agent": "claude",
  "trigger": "schedule",
  "outcome": "ready",
  "review": null,
  "needs_review": true,
  "reason": null,
  "started_ms": 1765159200000,
  "finished_ms": 1765160940000,
  "session": "01JEXAMPLESESSION000000000",
  "branch": "styrman/job-deps-20261208-0300",
  "base": "main",
  "base_commit": "a1b2c3d4e5f6a7b8c9d0a1b2c3d4e5f6a7b8c9d0",
  "commits": 3,
  "files_changed": 4,
  "insertions": 120,
  "deletions": 87,
  "summary": "Updated serde, tokio and reqwest; fixed one breaking change in api.rs. All tests pass.",
  "checks": {"state": "passed", "summary": "214 tests pass · 38 s"},
  "new_files": []
}
```

- `trigger`: `schedule` | `wake` (a missed time, run on wake) | `watch` | `manual`.
- `outcome`: `running` | `ready` | `failed` | `no_change` | `skipped`.
- `review`: `null` | `merged` | `approved` (branch kept, ready to merge) | `discarded`.
- `needs_review`: `outcome` is `ready` or `failed`, it has a branch, and `review` is `null`.
  These are the Inbox items.
- `reason`: why it failed or was skipped, one line (`"ran past its budget of 45 min"`,
  `"skipped: claude near its limit (5h 93%)"`, `"skipped: the previous run is waiting for
  review"`, `"checks failed: 3 failing"`); else `null`.
- `session`: the agent's session (open it like any other); `null` for skipped runs.
- `branch`, `base`, `base_commit`: `null` when it never started; `branch` is also `null` once a
  run that ended without commits was cleaned up. After review `branch` stays set (as history).
- `commits`, `files_changed`, `insertions`, `deletions`: the branch against `base_commit`, at
  the end of the run.
- `summary`: the agent's last answer (up to 2,000 characters), `null` until it ends.
- `checks`: `state` is `passed` | `failed` | `timed_out` | `error`, or `null` when nothing ran
  (no commits, or no checks to run).
- `new_files`: watch runs: the new or changed files that fired it (repo-relative).

### Messages

**`get_jobs`** → `jobs`. `repo` optional: a folder inside a repo (only that repo; styrd also
starts looking at that repo's jobs from then on), or absent (every repo with jobs the phone may
see).

```json
{"type": "get_jobs", "repo": "/Users/me/work/harbor"}
```

```json
{
  "type": "jobs",
  "jobs": [JobInfo, …],
  "runs": [JobRun, …],
  "errors": [{"repo": "/Users/me/work/lab", "message": ".styrman/jobs.toml line 4: unknown key \"scheduel\" (did you mean \"schedule\"?)"}]
}
```

`runs` is newest first: every job's last 30. `errors`: files that don't parse (their jobs
don't run until fixed). styrd also sends `jobs` (for every repo, unasked) to each connected
phone whenever a job or run changes: a run starts or ends, a review, a pause.

**`run_job_now`** → `jobs` (with the new run), or `error` with why it can't (the previous run
still running or waiting for review, a bad file):

```json
{"type": "run_job_now", "repo": "/Users/me/work/harbor", "job": "deps"}
```

**`pause_job`** → `jobs`. `paused: false` resumes.

```json
{"type": "pause_job", "repo": "/Users/me/work/harbor", "job": "deps", "paused": true}
```

**`approve_job_run`** / **`discard_job_run`** → `job_run_reviewed`, or `error`:

```json
{"type": "approve_job_run", "run": "01JEXAMPLE0000000000000000"}
{"type": "discard_job_run", "run": "01JEXAMPLE0000000000000000"}
```

```json
{
  "type": "job_run_reviewed",
  "run": JobRun,
  "message": "main fast-forwarded to styrman/job-deps-20261208-0300 (3 commits)"
}
```

Other `message`s: `"branch styrman/job-deps-20261208-0300 is ready to merge (your checkout has
uncommitted changes)"`, `"discarded: worktree and branch removed"`.

**`get_job_run_diff`** → `job_run_diff`: the run's branch against its base commit, as a unified
diff (same format and limit as `changes`, 400 KB), and the stat:

```json
{"type": "get_job_run_diff", "run": "01JEXAMPLE0000000000000000"}
```

```json
{
  "type": "job_run_diff",
  "run": "01JEXAMPLE0000000000000000",
  "branch": "styrman/job-deps-20261208-0300",
  "base": "main",
  "stat": " Cargo.lock | 160 +++---\n src/api.rs |   4 +-\n 2 files changed, 77 insertions(+), 87 deletions(-)",
  "diff": "diff --git a/src/api.rs b/src/api.rs\n…",
  "truncated": false
}
```

After a discard (or a merge, once the branch is deleted) there's nothing to diff: `error`.

### Morning brief and push

`morning_brief` gains `jobs`: the runs that finished since the brief's start (not skipped
ones), newest first, as `JobRun`s. The headline adds *"3 jobs ran: 2 changes to review, 1
failed"*. Older apps ignore the field.

Push, once per run that ends `ready` or `failed`: title `Job ready: deps` / `Job failed: deps`,
body `<repo> · ` and the summary's first line (for a failure, the reason), category `JOB`, the session as usual, and
`request` = `job-<run id>`, so a tap can open the run.

## Permissions (team mode)

| message | needs |
|---|---|
| `get_jobs`, `get_job_run_diff` | read; non-owners only see repos inside their workspaces |
| `run_job_now`, `pause_job`, `approve_job_run`, `discard_job_run` | owner, or an approver who is a member of the repo's workspace |
