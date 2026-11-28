# Rustard: Architecture & Build Plan (v2, Rust)

`rustard` is a multi-provider AI coding agent for the terminal, written in Rust and shipped as one binary.
It has:
- a live view where you watch code being typed, plus the model's reasoning and logs, both in the terminal (TUI) and in a browser dashboard
- a built-in editor
- a native code graph ("graphify") and a minimal-code mode ("ponytail")
- a skill store
- branching session history that works across providers
- VS Code integration

Status:
- **Done:** M0, M1, M2 and M3 (hunk-by-hunk review), plus graphify (native, regex-based), ponytail mode, skills with a store, and context compaction.
- **Main UI:** Claude Code-style inline terminal UI (`src/ui.rs`).
- **Other frontends:** `--plain` and `--json` stay as they are. The IDE-style app is left to contributors (see `docs/UI_INTEGRATION.md`).
- **Command line:** a persistent shell (cd, pwsh or PowerShell 5.1, bash), background jobs (output, input, kill-tree), environment and git awareness, CLI guidance in the system prompt, always-confirm for destructive commands, and the todo_write tool.
- **Next:** tree-sitter for graphify, MCP client support, sub-agents, and syntax highlighting in diffs.

---

## 1. Decisions

| Topic | Decision |
|---|---|
| Language | **Rust**: single static binary, ~50 ms cold start, ~10–20 MB idle memory |
| Name / command | **Rustard**, command `rustard` |
| Where you type | **Terminal only** (REPL or TUI). The dashboard shows what's happening and has a file editor, but no chat input |
| Live view | **TUI split panes** (`rustard --tui`) **and** a browser dashboard |
| IDE | **VS Code extension** + **built-in editor** in the dashboard |
| graphify / ponytail | Built-in native versions. The real projects are used if you install them |
| History | Per-project sessions, cross-provider continuity, **branching / rewind / checkpoints** |
| Change review | **Per-hunk diff accept/reject** (in the terminal) |
| Providers | Tuned for **Groq** and **DeepSeek**. Also included: Gemini, OpenRouter, Ollama, OpenAI, Anthropic, Mistral, xAI, Together, Cerebras, LM Studio, plus any custom OpenAI-compatible URL |
| Skill store | Curated registry + install from any GitHub URL (Claude-compatible `SKILL.md`) |
| Safety | Reads run freely. Writes and shell commands need approval. `/auto` lets it run without asking |

---

## 2. Architecture

```
┌──────────────────────────── rustard (one process, tokio) ───────────────────────────┐
│  REPL (reedline)  ─┐                                                                │
│  TUI  (ratatui)   ─┼─► Agent loop ─► Provider adapters ─► Groq / DeepSeek / …       │
│                    │      │   ▲          (SSE streaming)                            │
│                    │      ▼   │                                                     │
│                    │    Tools: fs · search · shell · graphify · skills · web        │
│                    │      │                                                         │
│                    └── Event bus (tokio::broadcast) ──┬─► Session store (SQLite)    │
│                                                       ├─► Checkpoint store          │
│                                                       └─► HTTP server (axum)        │
│                                                            127.0.0.1:4545 SSE + API │
└──────────────────────────────────────────────────────────────┬──────────────────────┘
                                         ┌─────────────────────┴───────────────┐
                                 Browser dashboard                     VS Code extension
                       (embedded in binary: editor, thoughts,      (panel, follow edits,
                        logs, graph, sessions tree, skills)         IDE context → agent)
```

Everything the agent does becomes one typed `Event` on a broadcast channel. The REPL, the TUI,
the dashboard and VS Code each subscribe to it independently, so they can never drift out of sync.

### Crate layout
Start as a single binary crate with clear modules, and split it into a workspace only if build times hurt.

```
rustard/
  Cargo.toml
  src/
    main.rs            clap CLI entry
    config.rs          ~/.rustard/config.toml, provider presets, keys
    events.rs          Event enum + bus
    agent/             loop, system prompt, approvals, compaction
    providers/         openai_compat.rs, anthropic.rs, translate.rs, think_filter.rs
    tools/             fs.rs, search.rs, shell.rs, web.rs, graphify/, skills.rs
    session/           store.rs (SQLite), tree.rs, checkpoints.rs, export.rs
    review/            diff hunks + accept/reject
    stream/            partial_json.rs (live code extraction)
    ui/repl.rs         reedline REPL renderer
    ui/tui/            ratatui app: chat | code | thoughts | logs | tree
    server/            axum routes, SSE, token auth, embedded assets
  dashboard/           index.html + app.js + style.css (embedded with rust-embed)
  skills/              bundled skills (ponytail-lite, code-review, commit, test-writer, explain)
  registry.json        curated skill store catalog
  vscode-extension/    plain JS extension (no build)
  tests/
```

### Key crates
`tokio`, `reqwest` (rustls, streaming), `eventsource-stream`, `serde`/`serde_json`/`toml`,
`clap`, `reedline`, `ratatui` + `crossterm`, `syntect` (code highlighting in the TUI), `axum`
(SSE), `rust-embed`, `rusqlite` (bundled, FTS5), `similar` (diffs), `ignore` + `globset` +
`regex` (ripgrep's walker), `tree-sitter` plus language grammars, `anyhow`/`thiserror`,
`tracing`, `dirs`, `chrono`, `uuid`, `open`.

---

## 3. Providers and cross-provider continuity

- **Canonical message format**, stored in sessions: role, content, tool calls, tool results,
  reasoning, and the provider/model that produced it.
- **Two adapters stream normalized deltas** (`Text`, `Thinking`, `ToolDelta`, `Usage`, `Finish`):
  - `openai_compat` covers Groq, DeepSeek, Gemini, OpenRouter, Ollama, LM Studio, OpenAI, Mistral,
    xAI, Together, Cerebras and custom URLs.
  - `anthropic` covers Claude.
- **Where the reasoning comes from** (this feeds the thoughts pane):
  - DeepSeek's `reasoning_content`
  - Groq's or OpenRouter's `reasoning` field
  - `<think>…</think>` inside content, split out by a streaming filter (Groq Qwen/DeepSeek-distill)
  - Anthropic thinking blocks
- **Switching provider mid-chat** (`/provider`, `/model`):
  - Provider-specific leftovers are stripped. DeepSeek rejects `reasoning_content` being sent
    back, and Anthropic thinking signatures only work with Anthropic.
  - Tool-call IDs are reformatted for providers with strict rules (e.g. Mistral).
  - There's a table of context-window sizes per model. If the new model's window is smaller,
    history is compacted first.
  - Models without tool support drop to chat-only mode with a warning.
- **Groq/DeepSeek tuning:** per-model presets (llama-3.3-70b, qwen3-32b, gpt-oss on Groq;
  deepseek-chat / deepseek-reasoner), retries on 429 with backoff that respects `retry-after`,
  and a token/cost readout per session.
- **Keys:** environment variables (`GROQ_API_KEY`, `DEEPSEEK_API_KEY`, …) or `/key <provider> <key>`.
  `/models` lists what each provider actually offers.

---

## 4. Agent loop, tools, approvals, review

The agent repeats a simple loop:
1. Build the system prompt.
2. Stream the model's reply.
3. Collect its text, reasoning and tool calls.
4. Get approval where needed, then run the tools.
5. Append the results and go again.

It stops when the model makes no more tool calls or hits `maxSteps`.
**Ctrl+C** stops it cleanly. Any tool calls left unfinished are marked "interrupted" so the
history stays valid.

**Watching code being typed:** tool-call arguments arrive a few tokens at a time.
`partial_json.rs` reads `path` and `content` (or `old_string`/`new_string`) out of the
*incomplete* JSON as it arrives. It sends `CodeStream` deltas, so you see each character
before the file is even written.

| Tool | Approval | Notes |
|---|---|---|
| `read_file`, `list_dir`, `glob`, `grep` | no | gitignore-aware (`ignore` crate), fast |
| `write_file`, `edit_file` | **review** | per-hunk accept/reject (below), checkpointed |
| `run_shell` | **yes** | PowerShell on Windows / bash elsewhere, live output, timeout, killable |
| `web_fetch` | no | HTML stripped to text |
| `graphify` | no | build / report / query / path |
| `use_skill` | no | loads skill instructions on demand |

**Reviewing changes one hunk at a time:** before a write or edit is applied, rustard shows
the diff split into hunks.
- **REPL:** `[y] accept all · [n] reject · [h] go hunk-by-hunk (y/n/e per hunk) · [a] always for this session`.
  `e` opens the hunk in `$EDITOR` / VS Code.
- **TUI:** an interactive diff view. j/k moves between hunks, space toggles a hunk, Enter applies.
- Only the hunks you accept are applied. The model gets told exactly which hunks were rejected,
  so it can adjust.
- Config `review = "hunks" | "file" | "auto"`.

**System prompt:**
- environment info
- tool rules
- the skills index and any pinned skills
- project instructions (`RUSTARD.md` / `AGENTS.md` / `CLAUDE.md`)
- the active file and selection from VS Code
- branch summaries

---

## 5. Sessions: per-project, branching, checkpoints

**Storage:** SQLite at `~/.rustard/history.db`, with FTS5 full-text search.

```
sessions(id, title, project_dir, created, updated, pinned, tags, head_node)
nodes(id, session_id, parent_id, role, content_json, provider, model, ts, tokens)
branches(session_id, name, node_id)
checkpoints(node_id, file_path, before_blob_hash, after_blob_hash)
blobs(hash, data)          -- content-addressed, deduplicated
nodes_fts(content)         -- FTS5 index
```

**How branching works:** a conversation is a **tree of messages**, not a list. The current
conversation is the path from the root to `head`.

- `/rewind [n]` moves `head` back n turns. The newer turns stay saved as an automatic branch.
- **Typing after a rewind creates a fork**, so nothing is ever lost.
- `/branch <name>` names the current point. `/checkout <branch|node>` switches to it.
  `/branches` lists branches. `/tree` shows an ASCII tree.
- **Checkpoints:** every AI file change records before/after copies, tied to the message that
  made it.
  - `/rewind --files` (or `/checkout --files`) also puts your files back as they were at that point.
  - `/undo` reverts the last change.
  - `/diff <node>` shows what changed since a given point.
- `/fork` copies the current branch into a new session.

**Per project:** sessions are grouped by project folder (the git root, or the current folder).
- `/sessions` shows this project's sessions first.
- `rustard -c` continues the latest one here. `rustard --resume <id>` resumes a specific one.
- `/search <text>` does a full-text search across all sessions.
- Also: `/rename`, `/tag`, `/pin`, `/delete`, `/export` (Markdown), `/usage`.

**Compaction:** old messages get summarized when the context window fills up (automatically, or
with `/compact`). The summary becomes a node in the tree. The original messages are
**kept**, so you can still browse them in the tree and the dashboard.

---

## 6. Live views

### 6a. TUI (`rustard --tui`)
Full-screen layout:
- **Left:** chat and input.
- **Right:** tabs (F1–F5) for **Code** (live typing with syntect colors and auto-follow),
  **Thoughts** (per-step reasoning), **Logs** (tool calls, timings, shell output, tokens),
  **Diff review** and **Tree** (the branch graph).

Mouse and resizing are supported. Plain REPL mode stays the default, because it's better for
scrollback and copy/paste.

### 6b. Browser dashboard (`/dashboard`, http://127.0.0.1:4545)
- **Monaco editor:**
  - live typing in a read-only view
  - streaming edits shown as a diff
  - a **built-in editor**: open any file, edit, save with Ctrl+S
  - if you have unsaved changes in a file the agent wants to touch, you get a conflict warning,
    and the agent is told about your edits
- **Panes:** file explorer, Thoughts, Activity log (click an entry to expand it), a Graph view
  (force-directed; click a node to open the file), a sessions **tree view**, and a Skills store
  (Install/Remove buttons).
- **No chat input.** You type prompts and approvals in the terminal only.
- **Security:**
  - listens on localhost only
  - uses a random token for each run
  - checks the Host header, which blocks other websites and DNS-rebinding attacks

---

## 7. graphify (native) and ponytail

**graphify** uses `tree-sitter` grammars for JS/TS, Python, Rust, Go, Java, C/C++, C#, Ruby, PHP
and Lua. It pulls out files, symbols (functions, classes, types) and imports, then works out which
file each import actually points to.

- **Output:** `.rustard/graph.json` and `GRAPH_REPORT.md`. The report lists hub files, entry
  points, orphan files, external dependencies, a directory map and possible import cycles.
- **Actions:** `build` (incremental, based on file modification times), `report`,
  `query <name>` (shows neighbors), `path <a> <b>` (how A reaches B).
- **Real graphify:** if you install it (`uv tool install graphifyy`) and `graphify-out/` exists,
  rustard reads that richer output instead.

**ponytail:** `/ponytail` turns on a "smallest correct solution" ruleset in the system prompt.
It uses the bundled `ponytail-lite`, or the real ponytail if you install it from the store.

---

## 8. Skill store

- **Format:** a folder with a `SKILL.md` that has `name` and `description` frontmatter.
- **Where skills are found, in order:** the project's `.rustard/skills`, then
  `~/.rustard/skills`, then `~/.claude/skills`, then the bundled skills.
- **Catalog:** the bundled `registry.json`, merged with an optional remote registry URL.
  Initial entries: graphify, ponytail, and Anthropic's public skills (skill-creator,
  frontend-design, webapp-testing, mcp-builder).
- **Installing:** `/skills install <name | owner/repo | GitHub URL | …/tree/branch/subdir>`
  does a shallow `git clone`, finds the `SKILL.md`, and copies it in. A repo that only has
  rules files gets a `SKILL.md` generated for it.
- **Using skills:**
  - The model sees the skills index and loads one when it needs it.
  - `/skill <name>` pins a skill on for the session.
  - `/<skill-name> args` runs a skill directly.
- **Managing:** `/skills` lists them, `/skills search` finds them, `/skills remove` deletes one.
  The dashboard has a Skills tab for the same things.

---

## 9. VS Code extension (`vscode-extension/`, plain JS)

- **Open Panel:** shows the dashboard inside VS Code.
- **Start in Terminal:** runs `rustard` in VS Code's built-in terminal.
- **Ask About Selection:** fills the terminal prompt with your selected code, the file and the
  line range. You still press Enter yourself, so typing stays terminal-only.
- **Follow mode:** files the agent writes or edits open automatically.
- **IDE context:** your active file and selection are sent to the agent continuously.
- **Status bar:** shows the connection and the current model.
- **Finding rustard:** it reads the port and token from `~/.rustard/server.json`.

---

## 10. CLI surface

```
rustard                        REPL (+ dashboard server)
rustard --tui                  split-pane TUI
rustard -p "prompt" [--auto]   one-shot / scripting
rustard -c | --resume <id>     continue latest / specific session
rustard --provider deepseek --model deepseek-reasoner
rustard --no-dashboard --port 4600
```

**In-chat shortcuts:**
- `@path` attaches a file.
- Alt+Enter, or a trailing `\`, starts a new line instead of sending.
- Tab completes commands and paths.
- `/open <file>` opens it in VS Code.
- Ctrl+R searches your past prompts.

---

## 11. Milestones

| # | Milestone | Done when |
|---|---|---|
| M0 | Toolchain + skeleton: clap, config, event bus, CI-free `cargo test` | `rustard --version` runs |
| M1 | Providers + agent loop + core tools + approvals + REPL | Real coding task done end to end with **Groq** and **DeepSeek** |
| M2 | SQLite sessions: per project, tree, branching, rewind, checkpoints, search, compaction | Rewind + fork + `--files` restore works across restarts |
| M3 | Per-hunk diff review | Partially accepted edits applied, and the model is told which hunks were rejected |
| M4 | Dashboard: axum SSE, live code stream, thoughts, logs, tree view | Watching a file get typed live in the browser |
| M5 | Built-in editor (Monaco, explorer, save, conflict detection) | Editing alongside the agent safely |
| M6 | graphify (tree-sitter) + graph view, ponytail mode | Useful report on a real repo |
| M7 | Skill store (registry, GitHub install, dashboard tab, bundled skills) | Installing real graphify/ponytail from the store |
| M8 | TUI | `rustard --tui` solid in Windows Terminal |
| M9 | VS Code extension | Panel, follow mode, selection → prompt, IDE context |
| M10 | Polish: release build, README, `cargo install --path .` | Clean first run |

**Verification:**
- **Unit tests:** partial-JSON extraction, the think-tag filter, request translation per provider,
  session tree operations, hunk apply, and the graph extractor.
- **Live runs:** Groq and DeepSeek, using your keys.

---

## 12. Expected footprint
- Release binary: ~15–30 MB (mostly the tree-sitter grammars and the embedded dashboard).
- Cold start: under 50 ms. Idle memory: about 10–20 MB.
- Dashboard dependencies (Monaco, highlight) load from a CDN, so they add nothing to the binary.

---

## 13. Prerequisites (one-time, on your machine)
Rust isn't installed yet. In PowerShell:
```
winget install Rustlang.Rustup
winget install Microsoft.VisualStudio.2022.BuildTools --override "--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
```
Then open a new terminal and check with `cargo --version`.
