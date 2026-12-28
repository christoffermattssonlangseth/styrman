# Styrman for other apps

Another app (the first is Lunta) can run Claude and Codex through Styrman, in one folder you choose. It pairs once and gets its own token. That token reaches only sessions in that folder. Approvals still reach the Styrman app as usual, and the app can answer them too.

The API is version 1 (`api: 1`). It only grows: new message types, kinds and fields are added and nothing is renamed or removed. A client ignores `type`s, `kind`s and fields it doesn't know.

## What an app may do

The token is bound to:

- **one folder**: canonical (symlinks resolved), inside the Mac user's home, and the top of a git checkout (as `git` sees it; a stray `.git` isn't enough).
- **agents `claude` and `codex`**.

Allowed, only for shared sessions that are in exactly that folder (including ones you started there yourself):

- list, read and subscribe to them;
- start one (always in that folder);
- send a message, with attachments;
- answer approvals and questions;
- stop the current turn;
- fetch images and PDFs the agent showed (`styr show`).

"In that folder" means both where the session was started and where its agent is now. If the agent moves to a subfolder or another project, the session is out of the app's reach until it comes back. It is checked again for every message, event, page of history and file. If the folder itself is replaced by a link to somewhere else, the token reaches nothing.

Two kinds of approval are only answered on your phone, even in that folder: access to your mail, and spending a goal's review reserve. The app gets the `approval` event with no `choices`.

Everything else is refused: other sessions and folders (subfolders too), projects, jobs, forms, settings, the file browser, push registration, the Lead, team changes, and creating tokens. A phone token doesn't work on `/v1/app/…`, and an app token doesn't work on any phone route.

- **Team mode:** the app acts as the person who allowed the pairing and may do what that person may do from their phone right now: same role, same workspaces, same rules for who may approve which command. A viewer's app can only read. If the person loses the role or the workspace, or is removed, the app loses it too, also for a start that is still waiting in the usage queue. Only an owner's app may send terminal control characters. Codes from `styr pair --app` act as the team's owner.
- **Audit:** every action, and every refusal, is in the audit log as `via Lunta: …` with the device `app:<id>`. `list` is logged once per connection.
- **Agents:** when Styrman switches a start to another agent (usage balancing, or a substitute from the usage queue), it only picks one the token may run.
- **Limits**, all per token, however many sockets the app opens:
  - 30 WebSocket messages in a burst, then 5 a second (`error` with code `rate_limited`).
  - 60 HTTP requests and new sockets in a burst, then 10 a second (`429`). Three uploads or downloads run at a time; more wait.
  - 6 starts in 10 minutes (`rate_limited`).
  - 500 uploaded files and 1 GB in all. Files are removed after a week. Past that, an upload gets `507`, and a message with an inline attachment gets code `storage_full`.

## Pairing (PKCE)

1. The app makes a random `verifier` (43 to 128 characters) and its `challenge` = base64url-without-padding(SHA-256(verifier)). Then it opens:

   ```
   styrman://pair-app?app=lunta&dir=<folder>&challenge=<challenge>&callback=lunta://styrman-paired
   ```

   `dir` is absolute or starts with exactly `~/`. The app does not expand `~/`: the daemon expands it against its own user's home on the chosen Mac. A bare `~` and `~user` are refused.

2. The Styrman app asks: "Let Lunta run Claude/Codex in ~/Lunta Agent on <Mac>?", and lists what the app can and can't do. On **Allow** it sends the owner-only phone message `approve_app_pairing`.

3. The daemon checks the app name and its callback against the allowlist (only `lunta` → `lunta://styrman-paired` for now). It also checks the folder. Then it returns a one-time code, valid for 2 minutes and usable once. The Styrman app opens the callback:

   ```
   lunta://styrman-paired?code=K7M2Q9X4RT&mac=http%3A%2F%2Fmy-mac.tail1234.ts.net%3A4719&pin=<sha256>&dir=%2FUsers%2Fme%2FLunta%20Agent
   ```

   `mac` is this Mac's API base, using its MagicDNS name when known. `pin` is the SHA-256 of the local-network certificate, sent only when the Mac has one. `dir` is the canonical folder.

4. The app trades the code:

   ```http
   POST /v1/app/pair
   {"code": "K7M2Q9X4RT", "verifier": "<verifier>"}
   ```

   ```json
   {"token": "sa1.01JH…", "api": 1, "app": "lunta", "dir": "/Users/me/Lunta Agent",
    "agents": ["claude", "codex"], "id": "01JH…"}
   ```

   The code is used up by the first try. A wrong verifier also uses it up, so pairing has to start again. If the code is wrong, used or expired, or the verifier doesn't match, the reply is `403`. If the folder stopped qualifying, it's `400`. After too many wrong codes, pairing apps pauses for a minute (`429`). Phones aren't affected.

Without the phone, on the Mac: `styr pair --app lunta --dir "~/Lunta Agent"` prints a code for the same exchange, plus the `mac` and `pin`. Add `--challenge <challenge>` to require the verifier, or `--json` for JSON output. A code without a challenge needs no verifier: it was printed in your own terminal.

`styr pair --app` works only from the owner's own terminal. An agent's command (or any other caller that isn't the owner at a terminal) is refused with `Only the owner can do this from their own terminal.`, and no code is made.

With `--json`, success prints one object on stdout:

```json
{"app": "lunta", "code": "K7M2Q9X4RT", "mac": "http://my-mac.tail1234.ts.net:4719", "pin": null,
 "dir": "/Users/me/Lunta Agent", "dir_display": "~/Lunta Agent", "host": "my-mac",
 "expires_ms": 1798300000000, "verifier_needed": false}
```

`pin` is `null` when the Mac has no local-network certificate. A refusal prints one object on stdout and exits non-zero:

```json
{"app": "lunta", "refused": true, "error": "Only the owner can do this from their own terminal."}
```

In text mode the same refusal is printed on stderr as `Error: …`, with exit status 1. The callback below has no `dir_display`: the app shows `dir`, or shortens `/Users/<name>/…` to `~/…` itself.

### The phone message (for the Styrman app)

```json
{"type": "approve_app_pairing", "app": "lunta", "dir": "~/Lunta Agent",
 "challenge": "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM", "callback": "lunta://styrman-paired"}
```

Owner only (in team mode, `owner` role). The reply:

```json
{"type": "app_pairing_code", "app": "lunta", "code": "K7M2Q9X4RT",
 "mac_url": "http://my-mac.tail1234.ts.net:4719", "pin": "ab12…",
 "dir": "/Users/me/Lunta Agent", "dir_display": "~/Lunta Agent",
 "callback_url": "lunta://styrman-paired?code=K7M2Q9X4RT&mac=…&pin=…&dir=…",
 "expires_ms": 1798300000000, "host": "my-mac"}
```

On a refusal (unknown app, wrong callback, bad folder, not the owner) the reply is `{"type": "error", "id": "app-pairing", "message": "…"}`.

### Refused on the phone

Cancel on the Allow sheet is a refusal, and so is closing the sheet while it still asks. The phone then:

1. opens the app's callback with `error=refused` at once, whether or not the Mac answers, so a waiting app stops:

   ```
   lunta://styrman-paired?error=refused
   ```

   There is no `code`, `mac`, `pin` or `dir` in it. An app should check `error` first: if it is set, nothing else in the URL is for pairing.

2. tells the Mac, so the refusal is in the audit log, with the owner-only message:

   ```json
   {"type": "deny_app_pairing", "app": "lunta", "dir": "~/Lunta Agent",
    "challenge": "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM", "callback": "lunta://styrman-paired"}
   ```

   `callback` is optional, as for approval. The reply is `{"type": "app_pairing_refused", "app": "lunta", "callback_url": "lunta://styrman-paired?error=refused"}`. Nothing is made: no code exists after a refusal, and a later Allow for the same link works as usual. An unknown app, a callback other than the app's, or a bad challenge is an `error` with id `app-pairing`.

The terminal has no refusal to wait for: `styr pair --app` prints its code at once, and a code nobody uses expires in 2 minutes.

### Listing and revoking from the Styrman app

Owner only, like the message above:

```json
{"type": "list_apps"}
{"type": "revoke_app", "id": "01JH…"}
```

Both are answered with the apps that still have access:

```json
{"type": "apps", "apps": [{"id": "01JH…", "name": "Lunta (app) · ~/Lunta Agent",
 "created_ms": 1798300000000, "last_seen_ms": 1798300500000}]}
```

`last_seen_ms` is absent until the app has connected. A refusal is `{"type": "error", "id": "apps", "message": "…"}`.

## The API

`GET /v1/app/ws` with `Authorization: Bearer <token>`, on the Tailscale address or on loopback (`http://127.0.0.1:4719`, for Mac apps): it's the same token on both. Every message is a JSON text frame with a `type`. Replies to `start`, `send` and `answer` echo the optional `id` you sent with them.

### App → Styrman

```json
{"type": "hello", "api": 1}
{"type": "list"}
{"type": "subscribe", "session": "01JH…", "after_seq": 42}
{"type": "unsubscribe", "session": "01JH…"}
{"type": "start", "agent": "claude", "prompt": "Summarize the new papers", "attachments": [], "id": "s1"}
{"type": "send", "session": "01JH…", "text": "Use the PDF too", "attachments": [{"upload": "20261226-101500-paper.pdf"}], "id": "m1"}
{"type": "answer", "request": "01JR…", "decision": "allow", "id": "a1"}
{"type": "answer", "request": "01JR…", "decision": "deny", "note": "Don't touch the bibliography"}
{"type": "answer", "request": "01JR…", "decision": "allow", "answers": {"Which paper?": "Lee 2021"}}
{"type": "stop", "session": "01JH…"}
```

- **`subscribe`** first sends the events after `after_seq` (absent or 0 means from the start), then `subscribed {session, last_seq}`, then live events. To resume after a reconnect, subscribe with the last `seq` you saw. A subscription ends with `unsubscribed {session, message}` when the app may no longer read the session: its agent left the folder, it is no longer shared, or rights changed. Subscribe again from the last `seq` once `list` shows it.
- **`answer`**: `allow` picks the agent's "allow once", and `deny` its "deny". A question (`kind: question`) takes `answers` (question → chosen label, or a list of labels) with `decision: allow`. A deny's `note` is sent to the agent as the next message. `session` is optional: the daemon finds the request among the folder's sessions.
- **Attachments**: either inline, `{"name": "fig.png", "data": "<base64>"}`, or uploaded first with `POST /v1/app/upload?name=fig.png` (the raw bytes, token in the header), which returns `{"upload": "<name>"}`. You can send at most 10 per message. Files go to Styrman's data folder, never into the repository, and their paths are added at the end of the message. Size limits match the phone's (25 MB, or 100 MB for video). A message over the socket can be at most 16 MB.
- **`stop`** stops the current turn, as the phone's stop button does.
- **`start`** gets `started` (the session is open) or `queued` (the Mac's usage queue holds it, with the reason in `message`). A queued start doesn't come back as `started`: it runs when usage allows, with no message on the socket, so find the session with `list`. A start that loses access while it waits (the token, its person or its folder) doesn't run.

### Styrman → app

```json
{"type": "hello", "api": 1, "features": ["list", "start", "send", "answer", "stop", "subscribe", "attachments", "files"],
 "app": "lunta", "dir": "/Users/me/Lunta Agent", "agents": ["claude", "codex"], "host": "my-mac"}
{"type": "sessions", "sessions": [{"id": "01JH…", "agent": "claude", "title": "Summarize papers",
 "status": "waiting", "updated": 1798300000000, "last_seq": 57}]}
{"type": "session", "session": {"id": "01JH…", "agent": "claude", "status": "working", "updated": 1798300001000, "last_seq": 58}}
{"type": "subscribed", "session": "01JH…", "last_seq": 57}
{"type": "unsubscribed", "session": "01JH…", "message": "Not allowed: that session isn't in this app's folder."}
{"type": "started", "session": "01JH…", "id": "s1"}
{"type": "queued", "message": "Claude is out of usage until 14:00", "id": "s1"}
{"type": "sent", "session": "01JH…", "queued": false, "id": "m1"}
{"type": "answered", "request": "01JR…", "id": "a1"}
{"type": "stopped", "session": "01JH…"}
{"type": "error", "code": "denied", "message": "Not allowed: that session isn't in this app's folder.", "id": "m1"}
```

`status` is `working`, `needs_approval`, `waiting`, `error` or `done`. Error codes: `denied`, `not_found`, `bad_request`, `rate_limited`, `storage_full`, `failed`, `unsupported_api`.

Events: `{"type": "event", "session", "seq", "at_ms", "kind", …}`. `seq` increases within a session. Kinds the app doesn't see (reasoning, plans, checks) are skipped, so there can be gaps in `seq`.

```json
{"type": "event", "session": "01JH…", "seq": 58, "at_ms": 1798300001000, "kind": "status", "status": "working"}
{"type": "event", "session": "01JH…", "seq": 59, "at_ms": 1798300001100, "kind": "text_delta", "message": "msg_1", "text": "Reading "}
{"type": "event", "session": "01JH…", "seq": 60, "at_ms": 1798300001200, "kind": "message", "role": "assistant", "text": "Reading the PDFs.", "message": "msg_1"}
{"type": "event", "session": "01JH…", "seq": 61, "at_ms": 1798300001300, "kind": "tool", "call": "toolu_1", "title": "Run `ls papers`", "status": "running"}
{"type": "event", "session": "01JH…", "seq": 62, "at_ms": 1798300001400, "kind": "approval", "request": "01JR…",
 "title": "Run `rm draft.tex`", "detail": "rm draft.tex",
 "choices": [{"decision": "allow", "label": "Yes"}, {"decision": "deny", "label": "No"}]}
{"type": "event", "session": "01JH…", "seq": 63, "at_ms": 1798300001500, "kind": "question", "request": "01JS…",
 "title": "Which paper?", "questions": [{"question": "Which paper?", "header": "Paper", "multiSelect": false,
 "options": [{"label": "Smith 2020", "description": ""}, {"label": "Lee 2021", "description": ""}]}]}
{"type": "event", "session": "01JH…", "seq": 64, "at_ms": 1798300001600, "kind": "resolved", "request": "01JR…", "outcome": "allow"}
{"type": "event", "session": "01JH…", "seq": 65, "at_ms": 1798300001700, "kind": "file", "file": "a1b2.png", "name": "plot.png",
 "mime": "image/png", "url": "/v1/app/file/01JH…/a1b2.png"}
{"type": "event", "session": "01JH…", "seq": 66, "at_ms": 1798300001800, "kind": "turn_end", "reason": "end_turn", "last_message": "Done."}
```

- **`message`**: `role` is `user` or `assistant`. `text_delta` streams parts of the assistant message `message`; the `message` event with the same id replaces them.
- **`tool`** gives a summary only, never the input or output. Its `status` is `pending`, `running`, `completed` or `failed`.
- **`turn_end`**: `reason` is `end_turn` (the agent finished), `interrupted`, `failed`, `max_steps` or `refusal`. `last_message` is the agent's last text, when it has one.
- **`resolved`**: `outcome` is `allow`, `deny`, `answered` or `cancelled`. It is sent wherever the request was answered (the app, the phone, the terminal).
- **`status`** values are `started`, `working` or `ended`.
- **`file`**: fetch `url` with the token. Only images and PDFs are offered, up to 25 MB.

## Revoking

The app is listed with your devices as **Lunta (app) · ~/Lunta Agent**. To revoke it, run `styr devices revoke <id>` (the end of the id is enough), or revoke it in the Styrman app once that shows paired apps. The token stops working at once. Its sockets close even in the middle of a replay, an upload in progress is dropped, and a start waiting in the usage queue won't run. An open socket gets a close frame with no code and no reason (a client sees the close code 1005, "no status"), and then the connection ends. Each HTTP request with the token gets `401` from then on.

A socket also closes the same way when people, roles or workspaces change in team mode. Connect again: the token still works if its person still has access.

### Bad tokens and limits

A token that is missing or wrong gets `401` (`missing or invalid app token`). Its check comes first, so a bad token can get `429` before `401`: after 20 failed logins in a minute, every bad token gets `429` (`too many failed logins; try again in a minute`) until the minute is over. A good token is never blocked by that count. A bad token doesn't use up a good one's budget. A socket is refused the same way at connect time, as an HTTP response before any upgrade, so it never opens and gets no close frame.

### HTTP errors

An error reply is JSON with one `error` string: `{"error": "missing or invalid app token"}`. The status codes:

- `400`: a folder that doesn't qualify when pairing, or an upload that is bad.
- `401`: a missing or wrong token (see above).
- `403`: a wrong, used or expired code (`that code is wrong, used or expired`), or a verifier that doesn't match (`the verifier doesn't match; start pairing again`); `Not allowed: …` for a folder, session or action the token may not use; `this app's access changed` for an upload cut off by a revoke or a change.
- `404`: `no such file`, for a file the app may read but that is gone.
- `429`: the pairing pause (`too many failed pairings; try again in a minute`), failed logins (above), or the request budget (`too many requests; slow down`).
- `500`: an internal error, with its message.
- `507`: the upload storage is full (`storage_full` on a socket).

Socket errors are different: `{"type": "error", "code": "…", "message": "…", "id": "…"}`, with the codes listed above.
