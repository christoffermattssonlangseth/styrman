# Saved run forms

A saved run form gives people a repeatable way to start an agent session. The form lives in the checkout where the session runs. Its definition can go through the same review as the rest of the repository.

## Publish a form

From the checkout, create an example and edit it to fit the task.

```sh
styr forms new microscopy
styr forms show microscopy
styr forms accept microscopy
```

The example is also available in [microscopy-form.toml](examples/microscopy-form.toml). Use `styr forms accept` without a slug to review and accept all valid new or changed forms in the current checkout. Acceptance is stored by the daemon for that checkout and slug. The command requires an interactive terminal, displays the file changes and any changes to the resolved folder roots, and asks for confirmation. Use `--yes` to skip the question in a terminal; it does not work non-interactively. If the file changes again before acceptance, review the new version and rerun the command.

A form is a single `.styrman/forms/<slug>.toml` file. Use 1–40 letters, digits, hyphens, or underscores for slugs and field names. The file takes these settings.

| Setting | Meaning |
| --- | --- |
| `title`, `description` | Name and short explanation shown in the app. |
| `agent` | `claude`, `codex`, or `agy`. |
| `size` | `small`, `medium`, `large`, or `auto` (the default), using the same model and effort selection as `styr new --size`. |
| `worktree` | Set to `true` for the same isolated Git worktree as `styr new --worktree`, starting from the checkout's branch. Defaults to `false`. |
| `instructions` | Template containing placeholders such as `{{dataset}}`. Each placeholder must name a declared field. Values appear as quoted string literals, with line breaks and markup delimiters escaped. |
| `allow_edit` | Set to `true` to let the runner edit the rendered instructions before launch. Defaults to `false`. |
| `runners` | Optional team-mode list of person IDs. Get the IDs with `styr people --json`. Owners are always allowed; an empty list grants no other person access to run the form. |

Each `[[fields]]` entry has a unique `name`, a `label` for the runner, and a `kind`. Fields are required by default. Set `required = false` to allow omission, optionally with a `default` (for example, `default = "DAPI"`, `default = 20`, or `default = true`). The daemon validates and fills defaults; an omitted optional field without a default becomes an empty string, and an omitted boolean defaults to false.

| Kind | Value and settings |
| --- | --- |
| `folder` | An existing directory within one of the field's `roots`. Roots can be relative to the repository, such as `data/incoming`, or explicit folders under the daemon user's home, such as `~/Datasets/microscopy`. The app browses only those roots. The daemon resolves symlinks before checking containment and records the resolved path. |
| `text` | Nonblank text. |
| `number` | A finite number, with optional inclusive `min` and `max`. |
| `choice` | One exact value from `choices`. |
| `boolean` | A yes/no switch in the app. Use `true` or `false` on the CLI. |

Unknown TOML keys and invalid values are rejected. Changes to the file, including comments, require acceptance before the form can run. A changed symlink target for a picker root also requires acceptance.

In team mode the owner publishes and accepts forms. Running requires workspace access and the same role and session permissions as starting a normal session. When `runners` is set, non-owners must also be on that list. Picker roots only constrain the folder text chosen for the prompt, not the agent’s working directory. The agent runs in the repository or its worktree; owners should choose narrow picker roots. Personal mode uses the machine user's existing paired-device or local CLI access.

## Run a form

Open **Forms** beside **Jobs** in the app. Choose a form, fill in the fields, preview the instructions, and press **Run**. If the owner allows editing, you can change the preview before running. The app opens the session on the Mac that hosts the form.

The CLI lists runnable forms from known checkouts with `styr forms`. Use the checkout containing the form for `show`, `accept`, and `run`.

```sh
styr forms run microscopy \
  --set dataset=data/incoming/batch-01 \
  --set channel=DAPI \
  --set limit=20 \
  --set 'label=Batch 01' \
  --set plots=true
```

Add `--edit` to edit the rendered text in `$VISUAL` or `$EDITOR` when the form allows it.

## Find a run

The form's **Runs of this form** page lists earlier runs. From a session, tap **Started from form** to see its inputs, final instructions, runner, and start time. Members of a workspace can see the history (including inputs and instructions) of runs of its forms; do not put secrets in form inputs or instructions. The daemon stores these details with the session ID, so a later edit to the form leaves the run's record intact. `styr forms show <slug>` shows the current definition, acceptance status, and recent runs.
