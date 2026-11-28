# Building a UI for Rustard

Rustard's agent core is UI-agnostic. The terminal REPL is just one frontend. This guide is for
contributors building richer ones, for example:

- an IDE-style desktop app like Cursor or VS Code, with an editor, file tree, live code and
  reasoning panes
- a VS Code / JetBrains extension
- a web dashboard
- a better full-screen TUI

There are two ways to connect. **Option A is recommended** for anything that isn't written in Rust.

| | A. Out-of-process: `rustard --json` | B. In-process: Rust frontend |
|---|---|---|
| Language | Any (TypeScript, Python, Go, C#…) | Rust |
| How | Spawn `rustard --json` and talk JSON lines over stdin/stdout | Subscribe to the event bus inside the binary |
| Good for | Tauri/Electron IDE app, VS Code extension, web dashboard | TUI improvements, new built-in modes |
| Example | [`examples/json_client.mjs`](../examples/json_client.mjs) | [`src/repl.rs`](../src/repl.rs), [`src/tui.rs`](../src/tui.rs) |

---

## The event model

Everything the agent does is emitted as an `Event` (defined in [`src/events.rs`](../src/events.rs)) on one
broadcast bus. Every frontend renders the same stream, which keeps them consistent with each other.

A typical turn looks like this:

```
user → step → thinking* → text* → tool_start → code_stream* → tool_call
     → approval_request → approval_resolved → tool_output* → tool_result
     → step → text* → usage → done
```

`*` means the event repeats as tokens stream in. Concatenate the `delta`s.

### Event reference

All events are JSON objects with a `type` field.

| `type` | Fields | Meaning / how to render |
|---|---|---|
| `user` | `text` | The user's prompt (echoed back, including any expanded `@file` attachments). |
| `step` | `step`, `provider`, `model` | A new model request within the turn. Useful as a divider in a "thoughts" pane. |
| `text` | `delta` | Streaming assistant answer text (Markdown). Append it to the current assistant message. |
| `thinking` | `delta` | Streaming reasoning. Render it in a separate "thoughts" pane. Not every model produces it. |
| `tool_start` | `id`, `name` | The model started emitting a tool call. Its arguments are still streaming. |
| `code_stream` | `id`, `tool` (`"write"`\|`"edit"`), `path`, `delta`, `old` | **Live code typing.** For `write`, append `delta` to the file buffer for `path`. For `edit`, `old` arrives once (the text being replaced), and `delta`s build up the new text. Use this to animate an editor as the model types. Arrives *before* `tool_call`. |
| `tool_call` | `id`, `name`, `summary`, `args` | The arguments are complete and parsed. `summary` is a short label, for example a file path or a command. |
| `approval_request` | `id`, `tool`, `summary`, `detail`, `hunks` | The agent is **blocked** until you answer with an `approve` request. `detail` is a plain-text preview: a unified diff or the command. For file changes, `hunks` is a list of `{header, lines}`, where each line starts with `' '` (context), `'-'` (removed) or `'+'` (added). Use it to let the user accept individual hunks. |
| `approval_resolved` | `id`, `decision` (`allow`\|`deny`\|`always`) | Someone answered, either your UI or another frontend. Close your dialog. |
| `tool_output` | `id`, `chunk` | A live line of shell output from `run_shell`. |
| `file_diff` | `id`, `path`, `added`, `removed`, `hunks` | A file was changed, and this is the diff of what was actually written. It's sent just before `tool_result`. Use it to show the change, as Claude Code does. |
| `tool_result` | `id`, `name`, `ok`, `output` | The tool finished. After `write_file` or `edit_file`, reload that file from disk. |
| `todos` | `items` (list of `{content, status}`, where status is `pending`, `in_progress` or `completed`) | The agent's task checklist changed. Show it as a checklist, and show the `in_progress` item as the current activity. |
| `usage` | `input`, `output` | Token usage of the last model request. |
| `log` | `msg` | Informational notice, such as "Interrupted." |
| `error` | `msg` | The turn failed, for example with a provider error. Show it to the user. |
| `done` | (none) | The turn is over and the agent is idle again. |

The tools a model can call are `read_file`, `write_file`, `edit_file`, `list_dir`, `glob`,
`grep`, `run_shell` (which can start background jobs), `shell_output`, `shell_input`, `shell_kill`,
`shell_list`, `todo_write`, `web_fetch`, `graphify` (a code knowledge graph) and `use_skill`.
Output from background jobs is only returned through `shell_output`. It is not streamed as `tool_output`. Only `write_file`, `edit_file` and `run_shell` ask for
approval, and only when auto-approve is off.

---

## Option A: the `--json` protocol

```
rustard --json          # in the project directory the agent should work in
```

- **stdin:** one JSON request per line.
- **stdout:** one JSON message per line. These are the events above plus the replies below.
- **stderr:** human-readable diagnostics only. Don't parse it.
- The working directory of the process is the project the agent works in.
- Sessions are saved automatically, exactly as in the terminal. The flags `-c` (continue the
  latest session) and `-r <id>` work here too, as do `--provider`, `--model` and `--auto`.

### On startup

```json
{"type":"ready","version":"0.1.0","protocol":1,"provider":"groq","model":"openai/gpt-oss-120b","has_key":true,
 "session_id":null,"title":"new session","messages":0,"context":{"used":1500,"window":131072},
 "pinned":[],"auto_approve":false,"cwd":"C:\\code\\myproj"}
```

Check `protocol` and refuse to run if it's newer than the version your UI supports.

### Requests

| Request | Reply | Notes |
|---|---|---|
| `{"type":"prompt","text":"fix the failing test"}` | stream of events ending in `done` | `@path` mentions in `text` attach files. Returns an `error` if a turn is already running. |
| `{"type":"approve","id":"<id>","decision":"allow"}` | `approval_resolved` | `decision` is `allow`, `deny` or `always` (always = allow this tool for the rest of the session). For file changes, add `"hunks":[true,false,…]`, one entry per hunk in the request, to apply only the hunks you accept. The model is told which were rejected. |
| `{"type":"cancel"}` | `log` "Interrupted." then `done` | Stops the current turn, like Ctrl+C. |
| `{"type":"state"}` | `state` (same shape as `ready`) | Use it for status bars: model, session, context meter, pinned files. |
| `{"type":"providers"}` | `{"type":"providers","providers":[{"name","kind","model","has_key","current"}]}` | For a provider dropdown. |
| `{"type":"models","provider":"groq"}` | `{"type":"models","provider","current","models":[ids]}` or `{"error"}` | A live list from the provider's API. `provider` is optional and defaults to the current one. |
| `{"type":"set_model","provider":"deepseek","model":"deepseek-chat"}` | `state` | Switches provider and/or model. The conversation continues. |
| `{"type":"command","line":"/sessions"}` | `{"type":"command_result","lines":[…],"refill":null,"submit":null,"quit":false}` | Runs any [slash command](../README.md#usage) (sessions, rewind, tree, checkout, pin, compact, skills, graphify, key…). `refill` is text to put back into the input box, for example after `/rewind`. `submit` is a prompt to send next, for example after `/<skill-name> task`. |
| `{"type":"quit"}` | (process exits) | |

`state`, `providers`, `models`, `set_model` and `command` need the agent to be idle. While a turn
is running they return `{"type":"error","msg":"agent is busy"}`.

### Minimal client (TypeScript / Node)

```ts
import { spawn } from 'node:child_process';
import readline from 'node:readline';

const agent = spawn('rustard', ['--json'], { cwd: projectDir });
const send = (r: object) => agent.stdin.write(JSON.stringify(r) + '\n');

readline.createInterface({ input: agent.stdout }).on('line', (line) => {
  const ev = JSON.parse(line);
  switch (ev.type) {
    case 'text':             chat.append(ev.delta); break;
    case 'thinking':         thoughts.append(ev.delta); break;
    case 'code_stream':      editor.streamInto(ev.path, ev.delta, ev.old); break;
    case 'approval_request': showDialog(ev).then(d => send({ type: 'approve', id: ev.id, decision: d })); break;
    case 'tool_result':      if (ev.ok && /write_file|edit_file/.test(ev.name)) editor.reloadFromDisk(); break;
    case 'done':             setIdle(); break;
  }
});

send({ type: 'prompt', text: 'add a --verbose flag' });
```

You can run [`examples/json_client.mjs`](../examples/json_client.mjs) as-is:

```
cargo build
set RUSTARD_BIN=target\debug\rustard.exe        # PowerShell: $env:RUSTARD_BIN = "target\debug\rustard.exe"
node examples/json_client.mjs "create hello.py that prints the date and run it"
```

### Tips for an IDE-style app (Cursor / VS Code-like)

- **Editor pane:** open a buffer when `code_stream` starts for a new `id`, and append `delta`s with
  a blinking caret. For edits, show a diff with `old` on the left and the streaming new text on the
  right. On `tool_result`, reload the real file.
- **Thoughts pane:** append `thinking` deltas, and insert a header on each `step`.
- **Logs pane:** `tool_call`, `tool_output`, `tool_result`, `usage`, `error`.
- **Model picker:** call `providers`, then `models` for the chosen provider, then `set_model`.
  This is the same flow as the terminal's `/model` menu.
- **File tree + context:** `{"type":"command","line":"/pin src/lib.rs"}` keeps a file's current
  content in context every turn. `@path` in a prompt attaches a file once. The `state.context`
  field drives a context meter.
- **History panel:** `/sessions`, `/resume <n>`, `/search <text>`, `/tree`, `/checkout <id>` and
  `/rewind [n] [--files]` are all available through `command`.
- **One process per project/window.** The agent works in its process's working directory.

---

## Option B: an in-process Rust frontend

The pieces you need are all in `src/`:

- `events::Bus`: `bus.subscribe()` gives you a `broadcast::Receiver<Event>`.
- `events::Approvals`: call `approvals.resolve(&id, Decision::Allow)` when the user answers an
  `ApprovalRequest`.
- `agent::Agent`: shared as `Arc<tokio::sync::Mutex<Agent>>`. Start a turn with
  `rt.spawn(async move { agent.lock().await.run(text, cancel_token).await })`.
  Cancel it with the `CancellationToken`.
- `commands::run(line, &mut agent)`: every slash command. It returns plain-text lines.
- `providers::list_models(&client, &provider)`: a live model list.
- `repl::Shared`: the bundle of runtime, agent, bus, approvals and working directory that every
  frontend receives.

Add a module, add a flag in `src/main.rs`, and dispatch to your `run(shared)`.

[`src/ui.rs`](../src/ui.rs) is the default Claude Code–style inline UI. It uses a ratatui
inline viewport: finished output is printed above with `insert_before`, and a live area stays
pinned at the bottom.

[`src/tui.rs`](../src/tui.rs) (`rustard --tui`) is a working **reference** for an IDE-style layout,
built with ratatui. It has a file tree, context panel, chat, Code/Thoughts/Logs tabs, approval
pop-ups and a status bar, and it has a render test using ratatui's `TestBackend`. Treat it as a
starting point or a spec, not a finished product.

---

## Wanted

These are open for contributors. Open an issue to claim one:

- [ ] **Desktop IDE app** (Tauri + Monaco, or Electron) on top of `--json`
- [ ] **VS Code extension**: a panel UI, follow-the-agent (open files as they're edited),
      sending the current selection as context
- [ ] **Web dashboard**: a small HTTP + SSE bridge exposing the same events as `--json`
- [ ] **TUI polish**: syntax highlighting (syntect), mouse support, a session/branch browser
- [ ] **Diff review UI**: render `approval_request.hunks` with accept/reject per hunk. The protocol already supports it.

If your UI needs something the protocol doesn't offer, open an issue proposing the new request
or event. Additions are backwards-compatible. A breaking change increases `protocol`.
