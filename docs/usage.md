# Usage balancing

Run `styr usage` to see each agent's usage windows, reset times, reading sources,
and ages. `styr usage --json` includes the reading confidence. The Usage screen
in Styrman shows the same budget readings. Karv's own charts can also appear on
the phone.

## Readings and probes

Styrman reads the Karv snapshot, Codex's rate-limit logs, and quota errors from
agents. A window whose reset time has passed shows an assumed 0% until a newer
reading arrives. An agent's active quota error takes precedence over Karv.
After that error's reset, a successful run also supersedes an older Karv
reading that still reports the agent as out.

For a medium or large start with an assumed reading, a reading over two hours
old, or no reading, Styrman can ask an installed agent to reply “OK”
in a scratch directory. A probe uses the existing login, times out after eight
seconds, and runs at most once per agent per 30 minutes. A successful response
confirms the agent can answer. A quota error records the reported reset time
when available. Percentages still come from the meters.

## Claude reserve

When reported weekly Claude usage is above 70%, Styrman holds back Claude
helpers, jobs, and night attempts. Your own Claude sessions remain available.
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
reset time is known, or cancel if neither option is available.

- `styr config usage` shows the current values.
- `styr config usage wait-minutes 180` sets the automatic wait limit.
- `styr config usage timeout-minutes 10` sets the decision deadline.
- `styr status` shows queued starts and recent decisions. Use `styr status --queued --json`
  for scripts or `styr status --cancel-start <id>` to cancel.
- In the app, queued starts appear beside sessions and in Usage. Open a row's
  Actions menu to answer or cancel it.

The queue survives a daemon restart. If a launch was already in progress when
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
