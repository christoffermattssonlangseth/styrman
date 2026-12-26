# Styrman for other apps

Another app (the first is Lunta) can run Claude and Codex through Styrman, in one folder you choose. It pairs once and gets its own token. That token reaches only sessions in that folder. Approvals still reach the Styrman app as usual, and the app can answer them too.

The API is version 1 (`api: 1`). It only grows: new message types, kinds and fields are added and nothing is renamed or removed. A client ignores `type`s, `kind`s and fields it doesn't know.

## What an app may do

The token is bound to:

- **one folder**: canonical (symlinks resolved), inside the Mac user's home, and the top of a git checkout (it has a `.git`).
- **agents `claude` and `codex`**.

Allowed, only for shared sessions whose folder is exactly that folder (including ones you started there yourself):

- list, read and subscribe to them;
- start one (always in that folder);
- send a message, with attachments;
- answer approvals and questions;
- stop the current turn;
- fetch images and PDFs the agent showed (`styr show`).

Everything else is refused: other sessions and folders (subfolders too), projects, jobs, forms, settings, the file browser, push registration, the Lead, team changes, and creating tokens. A phone token doesn't work on `/v1/app/…`, and an app token doesn't work on any phone route.

- **Team mode:** the app acts as the person who allowed the pairing, and that person's role applies. A viewer's app can only read. A member's app can steer only that member's own sessions. Codes from `styr pair --app` act as the team's owner.
- **Audit:** every action, and every refusal, is in the audit log as `via Lunta: …` with the device `app:<id>`.
- **Rate limits:** 30 messages in a burst, then 5 a second per connection. At most 6 starts in 10 minutes per token. Past either limit the reply is `error` with code `rate_limited`.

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

   The code is used up by the first try. A wrong verifier also uses it up, so pairing has to start again. If the code is wrong, used or expired, or the verifier doesn't match, the reply is `403`. If the folder stopped qualifying, it's `400`. Wrong codes count toward the same brake as phone pairing codes.

Without the phone, on the Mac: `styr pair --app lunta --dir "~/Lunta Agent"` prints a code for the same exchange, plus the `mac` and `pin`. Add `--challenge <challenge>` to require the verifier, or `--json` for JSON output. A code without a challenge needs no verifier: it was printed in your own terminal.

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

- **`subscribe`** first sends the events after `after_seq` (absent or 0 means from the start), then `subscribed {session, last_seq}`, then live events. To resume after a reconnect, subscribe with the last `seq` you saw.
- **`answer`**: `allow` picks the agent's "allow once", and `deny` its "deny". A question (`kind: question`) takes `answers` (question → chosen label, or a list of labels) with `decision: allow`. A deny's `note` is sent to the agent as the next message. `session` is optional: the daemon finds the request among the folder's sessions.
- **Attachments**: either inline, `{"name": "fig.png", "data": "<base64>"}`, or uploaded first with `POST /v1/app/upload?name=fig.png` (the raw bytes, token in the header), which returns `{"upload": "<name>"}`. You can send at most 10 per message. Files go to Styrman's data folder, never into the repository, and their paths are added at the end of the message. Size limits match the phone's (25 MB, or 100 MB for video). A message over the socket can be at most 16 MB.
- **`stop`** stops the current turn, as the phone's stop button does.

### Styrman → app

```json
{"type": "hello", "api": 1, "features": ["list", "start", "send", "answer", "stop", "subscribe", "attachments", "files"],
 "app": "lunta", "dir": "/Users/me/Lunta Agent", "agents": ["claude", "codex"], "host": "my-mac"}
{"type": "sessions", "sessions": [{"id": "01JH…", "agent": "claude", "title": "Summarize papers",
 "status": "waiting", "updated": 1798300000000, "last_seq": 57}]}
{"type": "session", "session": {"id": "01JH…", "agent": "claude", "status": "working", "updated": 1798300001000, "last_seq": 58}}
{"type": "subscribed", "session": "01JH…", "last_seq": 57}
{"type": "started", "session": "01JH…", "id": "s1"}
{"type": "queued", "message": "Claude is out of usage until 14:00", "id": "s1"}
{"type": "sent", "session": "01JH…", "queued": false, "id": "m1"}
{"type": "answered", "request": "01JR…", "id": "a1"}
{"type": "stopped", "session": "01JH…"}
{"type": "error", "code": "denied", "message": "Not allowed: that session isn't in this app's folder.", "id": "m1"}
```

`status` is `working`, `needs_approval`, `waiting`, `error` or `done`. Error codes: `denied`, `not_found`, `bad_request`, `rate_limited`, `failed`, `unsupported_api`.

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
- **`tool`** gives a summary only, never the input or output.
- **`resolved`**: `outcome` is `allow`, `deny`, `answered` or `cancelled`. It is sent wherever the request was answered (the app, the phone, the terminal).
- **`status`** values are `started`, `working` or `ended`.
- **`file`**: fetch `url` with the token. Only images and PDFs are offered.

## Revoking

The app is listed with your devices as **Lunta (app) · ~/Lunta Agent**. To revoke it, run `styr devices revoke <id>` (the end of the id is enough). Revoking closes its socket at once and the token stops working.
