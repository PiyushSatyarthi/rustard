mod agent;
mod commands;
mod config;
mod diff;
mod env;
mod events;
mod json_mode;
mod message;
mod picker;
mod prompt;
mod providers;
mod repl;
mod session;
mod skills;
mod stream;
mod tools;
mod tui;
mod ui;

use clap::Parser;
use std::io::IsTerminal;
use std::sync::Arc;

#[derive(Parser, Debug)]
#[command(name = "rustard", version, about = "Multi-provider AI coding agent for the terminal")]
pub struct Args {
    /// Run one prompt non-interactively and print the answer
    #[arg(short = 'p', long = "print")]
    pub print: Option<String>,
    /// Provider to use (groq, deepseek, openai, anthropic, gemini, openrouter, ollama, ...)
    #[arg(long)]
    pub provider: Option<String>,
    /// Model id for the provider
    #[arg(short, long)]
    pub model: Option<String>,
    /// Run writes and shell commands without asking
    #[arg(long)]
    pub auto: bool,
    /// Continue the most recent session in this project
    #[arg(short = 'c', long = "continue")]
    pub cont: bool,
    /// Resume a session by id (prefix)
    #[arg(short, long)]
    pub resume: Option<String>,
    /// Plain line-based chat (no live area), for simple terminals
    #[arg(long)]
    pub plain: bool,
    /// Experimental full-screen, IDE-style terminal UI (reference for UI contributors)
    #[arg(long)]
    pub tui: bool,
    /// Headless JSON-lines protocol on stdin/stdout for external UIs (see docs/UI_INTEGRATION.md)
    #[arg(long)]
    pub json: bool,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;

    let mut cfg = config::Config::load();
    if let Some(p) = &args.provider {
        cfg.provider = p.clone();
    }
    if let Some(m) = &args.model {
        cfg.models.insert(cfg.provider.clone(), m.clone());
    }
    if args.auto {
        cfg.auto_approve = true;
    }
    let cwd = std::env::current_dir()?;
    let bus = events::new_bus();
    let approvals = events::Approvals::default();
    let mut agent = agent::Agent::new(cfg, cwd.clone(), bus.clone(), approvals.clone());
    if let Some(id) = &args.resume {
        agent.resume(id)?;
    } else if args.cont {
        agent.resume_latest()?;
    }
    let shared = repl::Shared { rt, agent: Arc::new(tokio::sync::Mutex::new(agent)), bus, approvals, cwd };

    if let Some(prompt) = &args.print {
        repl::print_mode(&shared, prompt);
        return Ok(());
    }
    if args.json {
        return json_mode::run(shared);
    }
    let tty = std::io::stdout().is_terminal() && std::io::stdin().is_terminal();
    if !tty || args.plain {
        repl::run(shared)
    } else if args.tui {
        tui::run(shared)
    } else {
        ui::run(shared)
    }
}
