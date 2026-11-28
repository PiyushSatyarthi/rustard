# Rustard

A fast, multi-provider AI coding agent for the terminal, written in Rust and shipped as a single binary.

- **Any provider, one conversation:** Groq, DeepSeek, OpenAI, Anthropic, Gemini, OpenRouter,
  Mistral, xAI, Together, Cerebras, Ollama, LM Studio, or any OpenAI-compatible URL. Switch
  mid-chat and the history carries over.
- **Claude Code–style terminal UI:** the conversation scrolls normally, and a live area stays
  pinned at the bottom. The live area shows the input box, what's running, a spinner with
  elapsed time and tokens, `/` command and `@file` completion, approval dialogs and a footer
  with the model and context usage.
- **See it work:** reasoning and code stream live as the model types.
- **Review changes hunk by hunk:** accept or reject each part of an edit separately. Every
  applied change is shown as a diff.
- **Skills and a skill store:** Claude-compatible `SKILL.md` skills. Bundled skills cover
  minimal-code ("ponytail"), code review, commits, tests and explanations. You can install more
  from GitHub, including the real graphify and ponytail.
- **graphify built in:** a code knowledge graph of files, symbols and imports that the agent
  uses to find its way around big repos.
- **Context compaction:** older messages are summarized automatically when the context fills
  up, and the originals stay in the history tree.
- **Hands on the command line:**
  - **A persistent shell.** `cd` carries over between commands, and PowerShell 7 is used when it's installed. The shell is non-interactive, with pagers and colour codes turned off.
  - **Background jobs** for dev servers and watchers. The agent can read their logs, type into their stdin, and kill the whole process tree.
  - **It knows your machine.** It sees your OS, your shell and its syntax, which tools are installed (git, node, python, cargo…), and the repo's git status.
  - **Clean output.** Colour codes are removed, progress bars collapse to their final line, and long output keeps both its start and its end.
  - **Destructive commands always ask**, even in auto mode. That covers things like `rm -rf /`, `git reset --hard`, force pushes, disk formatting and `curl | sh`.
- **Plans its work:** a todo checklist like Claude Code's, shown live, with the current task in the spinner.
- **Real tools:** read, write and edit files, search with gitignore awareness, and fetch web pages. Changes need your approval.
- **History that branches:** sessions are saved per project in SQLite, with full-text search.
  You can rewind, branch and check out a branch, and file checkpoints let you undo the AI's edits.
- **Built for UIs:** `rustard --json` exposes a JSON-lines protocol, so an IDE app, an editor
  extension or a web dashboard can drive the agent. See [docs/UI_INTEGRATION.md](docs/UI_INTEGRATION.md).

The release build is about 11 MB and starts in about 15 ms.

## Install

```
git clone https://github.com/PiyushSatyarthi/rustard
cd rustard
cargo install --path .
```

On Windows you also need the Visual Studio C++ Build Tools. See [CONTRIBUTING.md](CONTRIBUTING.md#setup).

## API keys

Set an environment variable such as `GROQ_API_KEY`, `DEEPSEEK_API_KEY`, `OPENAI_API_KEY`,
`ANTHROPIC_API_KEY`, `GEMINI_API_KEY` or `OPENROUTER_API_KEY`.

Or save a key from inside Rustard with `/key groq <key>`. Keys saved this way are stored in plain
text in `~/.rustard/config.toml`.

Ollama and LM Studio need no key.

## Usage

```
rustard                      # interactive chat in the current project
rustard -c                   # continue the latest session here
rustard -r <id>              # resume a specific session
rustard -p "explain src/"    # one-shot; add --auto to allow writes and shell
rustard --provider deepseek --model deepseek-chat
rustard --json               # machine protocol for external UIs
rustard --plain              # simple line-by-line mode
rustard --tui                # experimental full-screen IDE-style UI
```

**In the chat:**
- Type `/` for the command menu and `@` to pick a file. Tab completes.
- Shift+Enter (or ending a line with `\`) adds a new line. ↑ and ↓ move through your past prompts.
- Esc interrupts the agent. Pressing Esc twice clears the input. Ctrl+C stops or clears, and pressed twice it exits.
- Shift+Tab toggles auto-accept. `?` shows the shortcuts.
- File writes, edits and shell commands ask first. You can answer yes, yes for the rest of the session, review each hunk, or no.

### Commands

| | |
|---|---|
| `/model` | pick a model from the current provider's live list (arrow keys, type to filter) |
| `/provider` | pick a provider, then a model |
| `/key <provider> <key>` | save an API key |
| `/sessions`, `/resume <n>` | browse and resume this project's sessions |
| `/search <text>` | full-text search across every session |
| `/rewind [n] [--files]` | go back n turns. What you type next starts a new branch, and `--files` reverts file changes too |
| `/tree`, `/checkout <id\|name>`, `/branch <name>` | list, switch and name branches |
| `/pin <file>`, `/context` | keep a file in context every turn; show context usage |
| `/compact` | summarize older messages to free up context |
| `/skills`, `/skills store`, `/skills install <x>` | list, browse and install skills (a store name, owner/repo, or a git URL) |
| `/skill <name>`, `/ponytail` | pin a skill on for every request; toggle minimal-code mode |
| `/<skill-name> <task>` | run a task with that skill |
| `/graphify [query]` | build the code graph, or query it for a file or symbol |
| `/undo` | revert the last file change |
| `/auto` | toggle auto-approve |
| `/export` | save the conversation as Markdown |
| `/help` | everything else |

## Contributing

PRs are welcome, especially **UI frontends**: a desktop IDE app, a VS Code extension, a web
dashboard or TUI polish.
- [docs/UI_INTEGRATION.md](docs/UI_INTEGRATION.md) documents the event model and the `--json` protocol.
- [examples/json_client.mjs](examples/json_client.mjs) is a working client.
- [CONTRIBUTING.md](CONTRIBUTING.md) covers setup and the code map.
- [PLAN.md](PLAN.md) is the roadmap.

## License

MIT
