# Rustard

A fast, multi-provider AI coding agent for the terminal, written in Rust and shipped as a single binary.

- **Any provider, one conversation:** Groq, DeepSeek, OpenAI, Anthropic, Gemini, OpenRouter,
  Mistral, xAI, Together, Cerebras, Ollama, LM Studio, or any OpenAI-compatible URL. Switch
  mid-chat and the history carries over.
- **See it work:** reasoning and code stream live as the model types.
- **Real tools:** read, write and edit files, search with gitignore awareness, run shell commands
  with live output, and fetch web pages. Changes need your approval.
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
rustard --tui                # experimental full-screen IDE-style UI
```

**In the chat:**
- `@path/to/file` attaches a file to your message.
- End a line with `\` to continue on a new line.
- Ctrl+C stops the agent. Ctrl+D quits.
- File writes, edits and shell commands ask before running: `y` (yes), `n` (no) or `a` (always for this tool).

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
