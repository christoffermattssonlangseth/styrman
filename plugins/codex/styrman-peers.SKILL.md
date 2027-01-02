---
name: styrman-peers
description: Talk to another AI coding agent the user has shared with Styrman (Claude, Codex, agy), only when the user asks you to, e.g. "ask Codex to review this", "check with Claude", "hand this to agy".
---
# Talking to other agents through Styrman

The user can share several coding-agent sessions with Styrman (Claude Code, Codex, agy), often working in different folders. Two commands reach them:

- `styr peers` lists the other shared sessions: id, agent, status, folder, and the first message.
- `styr ask <session> "<message>"` types your message into that session and prints its reply when its turn ends, which may take minutes. `<session>` is an agent name (`codex`, `claude`, `agy`) or an id from `styr peers`.
- An agent name gets you **a helper of your own** in your folder: Styrman starts that agent there for you (in a new terminal tab, shared with the user's phone), and later `styr ask` calls with the same name go to that same helper, so follow-ups keep their context. This is the normal way to consult another agent. Sessions that are already open belong to the user's own work: reach one only if the user asks for it, by its id from `styr peers`.
- **Say how big the task is** when Styrman has to start the agent (an agent name with no helper yet, or `styr new <agent> "<message>"`): add `--size small|medium|large` with your own judgment of the work. Small: a lookup, a rename, a one-file fix. Medium: a feature in a few files. Large: design, a tricky bug, a wide refactor. Styrman starts that agent with the model and effort the user set for that size (`styr config sizes`), e.g. `styr ask codex --size small "where is the retry limit set?"`. Use `--size auto` only if you can't judge; don't pass `--model` unless the user named one. The size only counts when an agent is started: if a helper started small struggles, start a new one with `styr new <agent> --size large "<message>"` (your later `styr ask <agent>` calls then go to it) instead of pushing the small one.
- **Handing your own work to a successor:** run `styr fresh` (it starts the new session in your folder with your handoff note and moves your helpers under it). Don't start a successor with `styr new`: that makes it your helper, and when you end, it and your other helpers are left with no session above them in the user's list. Starting a Styrman Lead (`styr lead`) is the user's own step: if one is needed, ask the user to start it.

Rules:

- **Only when the user asks you to** consult, ask or hand off to another agent. Never on your own initiative.
- Write the message so it stands on its own: the other agent doesn't see your conversation. Include file paths, what you want back, and any constraints, such as "read only, don't change files".
- The other agent keeps its own approvals; you can't make it run anything without the user approving.
- Report the reply to the user in your own words, and say which agent it came from.
- If `styr ask` says the other agent is waiting for your answer, or a limit is reached, tell the user instead of retrying.
- If `styr ask` or `styr peers` fails with "Operation not permitted", your sandbox blocked Styrman's socket. Ask to run it outside the sandbox if you can; otherwise tell the user that `styr setup` can allow these two commands, and don't retry.
- A message that starts with "Message from …, sent through Styrman" is another agent asking you something. Answer it normally; your reply goes back to it automatically.
