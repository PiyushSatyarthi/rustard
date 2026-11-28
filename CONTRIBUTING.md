# Contributing to Rustard

Thanks for helping. Issues and pull requests are welcome, and **UI work especially**: see
[docs/UI_INTEGRATION.md](docs/UI_INTEGRATION.md).

## Setup

- **Rust:** a stable toolchain from [rustup.rs](https://rustup.rs). The crate uses edition 2024.
- **Windows:** you also need the Visual Studio Build Tools with the "Desktop development with C++"
  workload, because SQLite is compiled from source.
  ```
  winget install Microsoft.VisualStudio.BuildTools --override "--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
  ```
  If built `.exe` files are blocked with "An Application Control policy has blocked this file",
  Windows Smart App Control is on. It blocks unsigned binaries, including Cargo build scripts.
- **macOS / Linux:** a C compiler (Xcode CLT or `build-essential`).

```
cargo build
cargo test
cargo run -- --help
```

To try changes without an API key, point a custom provider at a local OpenAI-compatible server
(Ollama, LM Studio, or a mock) in `~/.rustard/config.toml`:

```toml
provider = "local"
[custom_providers.local]
type = "openai"
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5-coder:7b"
```

Set `RUSTARD_HOME` to use a separate config and history directory while testing.

## Code map

| Path | What it does |
|---|---|
| `src/main.rs` | CLI flags; picks the frontend (REPL, `--json`, `--tui`, `-p`) |
| `src/agent.rs` | The agent loop: streaming, tool calls, approvals, checkpoints, rewind/checkout |
| `src/events.rs` | `Event` enum, broadcast bus, approvals. **The contract every UI renders.** |
| `src/providers/` | `openai.rs` (every OpenAI-compatible API) and `anthropic.rs`; SSE parsing, retries |
| `src/config.rs` | Provider presets, `~/.rustard/config.toml`, keys |
| `src/tools/` | `read_file`, `write_file`, `edit_file`, `list_dir`, `glob`, `grep`, `run_shell`, `web_fetch` |
| `src/stream.rs` | Incremental parsers: live code from partial JSON, `<think>` splitting |
| `src/session.rs` | SQLite history: sessions, message tree, branches, checkpoints, full-text search |
| `src/commands.rs` | Slash commands, shared by every frontend |
| `src/repl.rs` | Default terminal UI (Claude Code–style inline chat) |
| `src/picker.rs` | Arrow-key picker used by `/model` and `/provider` |
| `src/json_mode.rs` | `--json` protocol for external UIs |
| `src/tui.rs` | Experimental IDE-style full-screen TUI (`--tui`), a reference for UI work |
| `PLAN.md` | Roadmap and design decisions |

## Common changes

- **Add a provider.**
  - If it speaks the OpenAI chat-completions API, add a line to `presets()` in `src/config.rs`.
    That's all.
  - If it doesn't, add an adapter in `src/providers/` that emits `Delta`s, then route to it in
    `providers::stream`.
- **Add a tool.** Add a `ToolDef` in `src/tools/mod.rs`, dispatch it in `tools::run`, and add a
  `summarize` arm. Set `needs_approval: true` if it changes anything.
- **Add an event.** Add a variant to `Event` in `src/events.rs` and document it in
  `docs/UI_INTEGRATION.md`. Adding events is backwards-compatible: UIs ignore types they don't know.
- **Add a slash command.** Add it to `src/commands.rs` and the `HELP` text. It becomes available
  in every frontend, including `--json` through the `command` request.

## Pull requests

- Run `cargo fmt`, `cargo clippy` and `cargo test` before pushing.
- Keep PRs focused, and add a test for parsers, session logic and anything else that's easy to break.
- Never commit API keys. Keys belong in environment variables or `~/.rustard/config.toml`,
  which is outside the repo.
