# Usage balancing

Run `styr usage` to see each agent's usage windows, reset times, reading sources,
and ages. `styr usage --json` includes the reading confidence. The Usage screen
in Styrman shows the same budget readings. Karv's own charts can also appear on
the phone.

## Readings and probes

Styrman reads the Karv snapshot, Codex's rate-limit logs, and quota errors from
agents. A window whose reset time has passed shows an assumed 0% until a newer
reading arrives. An agent's active quota error takes precedence over Karv.
After that error's reset, a successful run supersedes an older Karv reading that
still reports the agent as out. When the error has no reset time, a later success
can clear it immediately. HTTP 429 alone does not establish an exhausted quota.

For a medium or large start with an assumed reading, a reading over two hours
old, or no reading, Styrman can ask an installed agent to reply “OK”
in a scratch directory. A probe uses the existing login, times out after 30
seconds, and runs at most once per agent per 30 minutes after a definite result.
An unknown result can be retried after five minutes. Styrman's hooks ignore
these probe sessions via `STYR_PROBE=1`. Other user-configured hooks may still run. A successful response
confirms the agent can answer. A quota error records the reported reset time
when available. Percentages still come from the meters.

## Claude reserve

When reported weekly Claude usage is above 70%, Styrman holds back Claude
helpers, scheduled jobs, and night attempts. Your own Claude sessions and manual job runs remain available.
Set the threshold with `styr config usage reserve 70`. A threshold of 100
leaves the full weekly window available to unattended work.

## Deferred starts and substitutions

If a large request, job, or night attempt hits a hard limit, Styrman can wait
for the requested agent or ask you to choose a substitute. Jobs, night attempts,
and `styr new --size large --wait-ok` automatically wait for a known reset
within the configured wait limit. For other large starts, interactive
`styr new` asks in the terminal and unattended starts ask on the phone.
Depending on the available information, you can wait for the reset, use the
suggested substitute, or cancel. With no answer, Styrman applies and records the
suggested choice. The default is to use the available substitute, wait if only a
reset time is known, or cancel if neither option is available. Terminal asks default to waiting for a known reset or canceling. Ctrl-C and closing terminal input cancel the queued start.

- `styr config usage` shows the current values.
- `styr config usage wait-minutes 180` sets the automatic wait limit.
- `styr config usage timeout-minutes 10` sets the decision deadline.
- `styr status` shows queued starts and recent decisions. Use `styr status --queued --json`
  for scripts or `styr status --cancel-start <id>` to cancel.
- In the app, queued starts appear beside sessions and in Usage. Open a row's
  Actions menu to answer or cancel it.

Queued jobs also appear in their job run history. The queue survives a daemon restart. If a launch was already in progress when
the daemon stopped, Styrman marks it for inspection to avoid starting it twice.
The launch output and session show the requested agent, the substitute and its
model, and the reason for the switch.

## Cost history

`styr usage history` shows approximate changes in percentage points per
completed session, grouped by agent and task size. `--json` includes sample
counts for each usage window. A sample requires comparable readings from the
same source and reset period, close to the session's start and end. Concurrent
usage can contribute to the change, and sessions without comparable readings
still count toward the group total.

## Routing and cheaper defaults

New sessions and helpers with a brief, and forms, use a shared work-kind
routing policy. The classifier is local and heuristic: it does not call an
agent. With the default light bias, routine edits use the small or medium
rung; design, architecture, security work and very long briefs use the large
rung. The judgment rung is Opus at medium effort, between Sonnet and Opus high.
A plain start with no brief or explicit size/model/effort passes no model or
effort flags: the agent uses its own defaults.

Jobs and exploratory nights without a size stay on their configured agent's
own defaults, without classification. Opt in per job with `routing = true`
in `.styrman/jobs.toml`, or per exploratory night with `routing: true` in
`.styrman/nights/<name>.yaml`. Alternatively specify `size = "small"` (TOML)
or `size: small` (YAML); `small`, `medium`, `large` and `auto` all apply
the routing/size policy. These settings never replace the job's or attempt's
named agent.

Run:

```sh
styr config routing
styr config routing set hands-on-code codex default medium
styr config routing set docs-tests-small-fix claude haiku low
styr config routing reset
styr config sizes bias
styr config sizes bias light     # or balanced / strong
styr new auto --size auto "Implement the new parser option"
```

The default Claude rungs are drive (Opus medium), plan-design and
security-review (Opus high), first-pass-review and hands-on-code (Sonnet
medium), re-review and context-pack (Opus medium), docs-tests-small-fix and
classify-route (Haiku low). Other agents use their equivalent size or judgment
rungs; the routing table displays the Claude examples for unedited rules.

A **named agent wins over routing rules**: a rule's model and effort are used
only if the rule names that same agent. This applies to sessions started from
the CLI or phone, helpers, jobs, nights (including comparisons) and forms.
Only `styr new auto` lets an explicit rule override choose the provider;
without a matching override it picks the installed, verified agent with the
most usage room, just as before. An unavailable rule provider falls back to an
installed, verified agent. An explicit size selects the corresponding work
kind without guessing (`auto` size classifies the brief).

An explicit model pins its provider: `styr new auto --model opus` uses
Claude. Conflicting named agent/model pairs are rejected rather than passing
the model to the wrong agent. With no size, a named model or effort bypasses
classification; `--effort high` alone uses the agent's own default model
with high effort. With a size, explicit model/effort values win over the
selected rung. Routing edits reject unknown agents, invalid model IDs for
that agent and invalid effort levels before saving. Use `default` to leave
the model or effort at the agent's own default.

`balanced` uses the previous size heuristics for routine work; `strong` leans
towards medium or large. The named design, review and judgment rules still
apply. Resetting routing removes overrides without changing the bias. Existing
queued starts retain the rule and model they were created with even if the
routing settings are edited before launch.

The session's size record carries the original routing reason separately from
any usage substitution, so a quota fallback does not erase the rule's choice.
A fallback for a judgment rule uses the receiving provider's judgment rung.
Usage balancing still applies after a sized/routed choice, separately
from routing. A named model prevents automatic near-limit switching; if a
queued substitution is chosen, its record explains that the original
model could not be used on the substitute.
The same record is surfaced in `styr status` and the session summary. The
rules have no effect on already running agent sessions or the user's own
agent settings; the model and effort are passed only as native launch flags.
