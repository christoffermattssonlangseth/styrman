# Night runs: explore and confirm

Design for Styrman's overnight experiments. Two kinds of run, kept apart on purpose:

- **Explore**: wide and cheap. A direction and a budget; agents try many things, everything is
  logged (dead ends too), and the morning brings a lab notebook of leads. Its results are labelled
  exploratory and can never be called a win.
- **Confirm**: narrow and locked. A plan fixed before the run; Styrman (not an agent) runs the
  evaluation; the morning brings a verdict with confidence intervals. Only a confirm run says
  "B wins".

Rhythm: explore one night, confirm the next ("Confirm tonight" on a lead pre-fills a plan).

## The plan

A plan is a YAML file in the folder, `.styrman/nights/<name>.yaml`, so it lives with the code and
shows up in review. Locking it stores the file's bytes and SHA-256 in the daemon; the run uses the
stored copy, and the report quotes the fingerprint.

```yaml
kind: confirm            # or explore
title: Faster agent, not worse
goal: Make the agent faster without it getting worse, on real tasks.
baseline: main           # branch or commit; resolved to a commit when locked
variants:                # confirm: given (branch/commit), or built by an agent from a brief
  - name: A
    ref: exp/cache-prompts
  - name: B
    ref: exp/smaller-model-for-tools
  - name: C
    brief: Batch the file reads.   # an agent builds it in its own worktree first
evaluation:
  command: python eval/run.py --tasks {tasks} --out {out}   # run by styrd in each variant's checkout
  tasks: eval/tasks.jsonl          # fingerprinted when locked
  holdout: { fraction: 0.3, seed: 7 }   # judged only on these; variants never see them
  repeats: 3
  seeds: [1, 2, 3]
  protected: [eval/]               # a variant that changes these is disqualified
  timeout_per_task: 300s
metrics:
  primary: { name: seconds, better: lower }
  guardrails:
    - { name: score, better: higher, margin: 0.01 }   # "not worse" = lower CI bound of Δ > -margin
alpha: 0.05
budget:
  stop_at: "07:30"
  max_agent_usage: 60%     # of each agent's window; the runner waits for windows, never exceeds
start_at: "18:00"
```

Explore plans have `direction`, `agents` (which and how many), `budget`, optionally an
`evaluation` used only to score leads, and no `metrics` verdict.

Data analysis confirm plans use `checks` instead of (or with) metrics; each is a command that
writes pass/fail and values:

```yaml
checks:
  - { name: seeds, command: "python analyse.py --seed {seed}", seeds: [1,2,3,4,5], agree_within: 0.02 }
  - { name: perturb, command: "python analyse.py --threshold {x}", values: [0.45, 0.5, 0.55] }
  - { name: controls, command: "python controls.py --out {out}" }   # known positives/negatives
  - { name: fresh, reproduce: true }   # rerun from a clean checkout and compare outputs' hashes
```

## The evaluation output

The command writes JSON Lines to `{out}`, one line per task and repeat:

```json
{"task": "t-0042", "repeat": 1, "seed": 1, "metrics": {"seconds": 41.2, "score": 1.0}, "ok": true}
```

Missing tasks, crashes and timeouts count as failures for that task, not as skipped.

## The runner (styrd)

A persisted state machine per run, so it survives restarts, crashes and usage limits:

`planned → locked → building (explore / brief variants) → frozen → evaluating → analysing → reported`
(or `stopped` at the budget, with a partial report).

- **Checkouts**: every variant and the baseline get their own git worktree at their resolved commit
  under the daemon's data dir. Nothing touches the user's checkout.
- **Freeze**: after building, each variant is a commit. Its `protected` paths are compared with the
  baseline's (tree hashes); a difference disqualifies the variant and says which file.
- **Evaluate**: styrd runs the command itself (not an agent) in each checkout, same environment,
  each repeat and seed, with per-task timeouts. Raw output is kept.
- **Analyse**: per variant against the baseline, on the holdout tasks only, paired by task:
  - primary metric: mean Δ with a 95% bootstrap CI (10,000 resamples, fixed seed);
  - guardrails: not-worse when the CI's bad-side bound stays within the margin;
  - flaky tasks (outcome differs across repeats of the same commit) listed separately and left out
    of the verdict;
  - several variants: Holm correction across them.
  - Verdict per variant: *better*, *not better*, *worse*, *disqualified*, *incomplete*.
- **Report**: Markdown plus a chart (PNG), saved as a **result package** (provenance: plan
  fingerprint, commits, task-set fingerprint, raw outputs). A morning notification links to it.
  "Apply B" creates a reviewable change (branch/patch); nothing is merged on its own.

## Explore mode

- Agents start from the direction, each in its own worktree (idea 5), as Pipeline tasks within the
  usage budget.
- Every attempt is logged: what was tried, commands, figures (result packages), outcome, and why it
  was dropped.
- Morning notebook: leads ranked by evidence (with the optional evaluation's numbers marked
  "exploratory"), dead ends with reasons, and a "Confirm tonight" per lead.

## Ideas as the night's work

An explore night can take its directions from the folder's ideas (the 💡 list):

- Pick ideas when planning (`ideas: [3, 7]` in the plan, or "pick small and medium ones"). Each idea
  is one direction, done by the agent the idea names ("(Codex, M)"), in its own worktree.
- Morning notebook: one entry per idea: what was built (its branch), tests passing or not,
  figures and screenshots as result packages, open questions; "Review", "Merge as a change" or
  "Discard". The idea gets a link to the attempt ("tried 7 Dec, branch ready"); it is marked done
  only when merged.
- Competing ideas can go to "Confirm tonight" to be measured.

## Approvals at night

Nobody is awake to press Allow, so the plan says what agents may do unattended:

```yaml
unattended:
  allow: [inside_worktree, "cargo test", "cargo build", "xcodebuild", "python eval/"]
  also: workspace_rules        # the workspace's Always allow rules
  otherwise: deny_and_log      # never wait; the notebook lists what was refused
```

Writes outside the agent's own worktree are always refused. Nothing a night does touches the
user's checkout or any branch but its own.

## Interfaces

- CLI: `styr night new [--explore|--confirm] <name>` (writes a plan template),
  `styr night check <name>` (validates; dry-runs the eval command on 3 tasks),
  `styr night lock <name>`, `styr night start <name> [--at 18:00]`, `styr night status [<id>]`,
  `styr night stop <id>`, `styr night report <id>`, `styr night apply <id> <variant>`.
- HTTP for the app: `GET /v1/nights`, `GET /v1/nights/{id}` (plan, state, per-variant progress, verdicts),
  `POST /v1/nights/{id}/{lock|start|stop}`, `POST /v1/nights/{id}/apply {variant}`,
  `POST /v1/nights/{id}/confirm {lead}` (explore → a confirm plan draft).
- App: a "Night runs" place.
  - The tonight view is a timeline like a night sky, 18:00 to 08:00: each variant a bar filling as
    it works, then the evaluation and the analysis.
  - The plan, shown locked, with its fingerprint.
  - The morning verdict, with a chart and confidence intervals, or the notebook.
  - Apply and Confirm tonight.

## Wire shapes (JSON, snake_case)

`GET /v1/nights` → `{"nights": [NightSummary]}`; `GET /v1/nights/{id}` → `NightDetail`.

```json
{
  "id": "01J…", "name": "faster-agent", "title": "Faster agent, not worse",
  "kind": "confirm", "folder": "/Users/me/work/harbor", "machine": "studio",
  "state": "evaluating",
  "plan_sha256": "9f2c…", "locked_ms": 1765123200000,
  "start_at_ms": 1765126800000, "stop_at_ms": 1765175400000,
  "started_ms": 1765126805000, "finished_ms": null,
  "variants": [
    {"name": "baseline", "commit": "a1b2c3d", "state": "evaluating", "progress": 0.62,
     "tasks_done": 744, "tasks_total": 1200, "verdict": null, "disqualified": null},
    {"name": "B", "commit": "e4f5a6b", "state": "done", "progress": 1.0,
     "tasks_done": 1200, "tasks_total": 1200,
     "verdict": "better",
     "primary": {"metric": "seconds", "delta": -9.4, "ci_low": -11.0, "ci_high": -7.9, "relative": -0.23},
     "guardrails": [{"metric": "score", "delta": -0.004, "ci_low": -0.008, "ci_high": 0.001,
                     "margin": 0.01, "ok": true}],
     "disqualified": null},
    {"name": "C", "commit": "c7d8e9f", "state": "disqualified", "progress": 0.0,
     "tasks_done": 0, "tasks_total": 1200, "verdict": "disqualified",
     "disqualified": "changed eval/score.py"}
  ],
  "stages": [
    {"name": "build", "started_ms": 1765126805000, "finished_ms": 1765130000000},
    {"name": "evaluate", "started_ms": 1765130000000, "finished_ms": null},
    {"name": "analyse", "started_ms": null, "finished_ms": null}
  ],
  "flaky_tasks": 12, "holdout_tasks": 360,
  "report_result_id": null,
  "notebook": null
}
```

- `kind`: `confirm` | `explore`.
- `state`: `planned` | `locked` | `building` | `frozen` | `evaluating` | `analysing` | `reported` |
  `stopped` | `failed`.
- `verdict`: `better` | `not_better` | `worse` | `disqualified` | `incomplete` | null.

`NightDetail` adds `"plan_yaml": "…"` (the locked text). For explore runs, `notebook` is:

```json
{"leads": [{"title": "Cache tool schemas", "evidence": "…", "result_ids": ["…"], "branch": "night/…/lead-1"}],
 "dead_ends": [{"title": "Smaller model for edits", "why": "score dropped 6 points"}]}
```

Actions:
- `POST /v1/nights/{id}/lock`, `/start`, `/stop` → `NightDetail`.
- `POST /v1/nights/{id}/apply {"variant": "B"}` → `{"branch": "…"}`.
- `POST /v1/nights/{id}/confirm {"lead": 0}` → `{"name": "…", "plan_yaml": "…"}`, a draft confirm plan.

## Build order

1. Confirm runs with given variants (branches/commits): plan, lock, checkouts, freeze, evaluate,
   analyse, report, CLI, API. (Claude)
2. App: Night runs place, timeline, plan, verdict, apply. (agy, against fixtures from step 1's types)
3. Agents in their own worktrees (idea 5). (Codex)
4. Brief variants and explore mode on top of 3; data-analysis checks.
5. Schedules (idea 8) for `start_at` and recurring nights.
