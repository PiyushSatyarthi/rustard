use crate::agent::Agent;
use crate::config::{Config, home};
use crate::events::{Approvals, Bus, Decision, Event};
use anyhow::Result;
use reedline::{FileBackedHistory, Prompt, PromptEditMode, PromptHistorySearch, Reedline, Signal, ValidationResult, Validator};
use regex::Regex;
use std::borrow::Cow;
use std::io::Write;
use std::sync::Arc;
use tokio::runtime::Runtime;
use tokio::sync::Mutex;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

// ---------- colors ----------
fn color_on() -> bool {
    std::env::var_os("NO_COLOR").is_none()
}
fn paint(code: &str, s: &str) -> String {
    if color_on() { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
}
fn gray(s: &str) -> String {
    paint("90", s)
}
fn red(s: &str) -> String {
    paint("31", s)
}
fn green(s: &str) -> String {
    paint("32", s)
}
fn yellow(s: &str) -> String {
    paint("33", s)
}
fn cyan(s: &str) -> String {
    paint("36", s)
}
fn bold(s: &str) -> String {
    paint("1", s)
}
fn think_style(s: &str) -> String {
    paint("2;3", s)
}

// ---------- prompt + multi-line ----------
struct RPrompt;
impl Prompt for RPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_indicator(&self, _: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed("› ")
    }
    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed("… ")
    }
    fn render_prompt_history_search_indicator(&self, h: PromptHistorySearch) -> Cow<'_, str> {
        Cow::Owned(format!("(search: {}) ", h.term))
    }
}

struct ApprovalPrompt;
impl Prompt for ApprovalPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_indicator(&self, _: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed("  [y]es / [n]o / [a]lways › ")
    }
    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_history_search_indicator(&self, _: PromptHistorySearch) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
}

struct Backslash;
impl Validator for Backslash {
    fn validate(&self, line: &str) -> ValidationResult {
        if line.ends_with('\\') { ValidationResult::Incomplete } else { ValidationResult::Complete }
    }
}

// ---------- renderer ----------
#[derive(PartialEq)]
enum Mode {
    None,
    Text,
    Think,
    Code(String),
    Shell(String),
}

struct Renderer {
    at_start: bool,
    mode: Mode,
    show_thinking: bool,
    show_code: bool,
    usage: (u64, u64),
}

impl Renderer {
    fn new(cfg: &Config) -> Self {
        Self { at_start: true, mode: Mode::None, show_thinking: cfg.show_thinking, show_code: cfg.show_code, usage: (0, 0) }
    }
    fn out(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        print!("{s}");
        self.at_start = s.ends_with('\n');
    }
    fn nl(&mut self) {
        if !self.at_start {
            self.out("\n");
        }
    }
    /// Writes possibly multi-line text with a prefix at the start of each line.
    fn prefixed(&mut self, s: &str, prefix: &str, style: fn(&str) -> String) {
        for seg in s.split_inclusive('\n') {
            if self.at_start {
                print!("{prefix}");
            }
            let body = seg.strip_suffix('\n');
            print!("{}", style(body.unwrap_or(seg)));
            if body.is_some() {
                println!();
                self.at_start = true;
            } else {
                self.at_start = false;
            }
        }
    }

    fn render(&mut self, ev: &Event) {
        match ev {
            Event::Text { delta } => {
                let mut d = delta.as_str();
                if self.mode != Mode::Text {
                    self.nl();
                    self.mode = Mode::Text;
                    d = d.trim_start_matches(['\n', '\r']);
                    if d.is_empty() {
                        self.mode = Mode::None; // wait for real text before printing the bullet
                        return;
                    }
                    self.out(&paint("97", "● "));
                }
                self.out(d);
            }
            Event::Thinking { delta } => {
                if self.mode != Mode::Think {
                    self.nl();
                    self.out(&gray("✻ "));
                    if !self.show_thinking {
                        self.out(&gray("thinking…\n"));
                    }
                    self.mode = Mode::Think;
                }
                if self.show_thinking {
                    self.out(&think_style(delta));
                }
            }
            Event::CodeStream { id, tool, path, delta, old } => {
                if !self.show_code {
                    return;
                }
                if self.mode != Mode::Code(id.clone()) {
                    self.nl();
                    let verb = if tool == "edit" { "editing" } else { "writing" };
                    self.out(&format!("{} {}\n", cyan("┌"), cyan(&format!("{verb} {path}"))));
                    self.mode = Mode::Code(id.clone());
                }
                if let Some(old) = old {
                    for l in old.lines() {
                        self.out(&format!("{} {}\n", cyan("│"), red(&format!("- {l}"))));
                    }
                }
                if tool == "edit" {
                    self.prefixed(delta, &format!("{} {}", cyan("│"), green("+ ")), green);
                } else {
                    self.prefixed(delta, &format!("{} ", cyan("│")), gray);
                }
            }
            Event::ToolCall { name, summary, .. } => {
                self.nl();
                self.out(&format!("{} {}{}\n", green("●"), bold(name), gray(&format!("({summary})"))));
                self.mode = Mode::None;
            }
            Event::ToolOutput { id, chunk } => {
                if self.mode != Mode::Shell(id.clone()) {
                    self.nl();
                    self.mode = Mode::Shell(id.clone());
                }
                let line: String = chunk.chars().take(400).collect();
                self.out(&format!("  {} {}\n", gray("│"), gray(&line)));
            }
            Event::ToolResult { name, ok, output, .. } => {
                self.nl();
                let lines: Vec<&str> = output.lines().collect();
                let brief = if *ok && name == "read_file" {
                    format!("read {} lines", lines.len())
                } else if *ok && name == "run_shell" {
                    lines.first().unwrap_or(&"").to_string()
                } else {
                    let mut b: Vec<String> = lines.iter().take(3).map(|l| l.chars().take(160).collect()).collect();
                    if lines.len() > 3 {
                        b.push(format!("… (+{} lines)", lines.len() - 3));
                    }
                    b.join("\n    ")
                };
                let brief = if *ok { gray(&brief) } else { red(&brief) };
                self.out(&format!("  {} {brief}\n", gray("⎿")));
                self.mode = Mode::None;
            }
            Event::FileDiff { path, added, removed, .. } => {
                self.nl();
                self.out(&format!("  {} {}\n", gray("⎿"), gray(&format!("{path}: +{added} -{removed}"))));
            }
            Event::ApprovalRequest { tool, detail, .. } => {
                self.nl();
                if !detail.is_empty() {
                    for l in detail.lines().take(80) {
                        let styled = if l.starts_with('+') {
                            green(l)
                        } else if l.starts_with('-') {
                            red(l)
                        } else {
                            l.to_string()
                        };
                        println!("  {} {styled}", yellow("│"));
                    }
                }
                println!("  {} {}", yellow("?"), yellow(&format!("Allow {tool}?")));
                self.at_start = true;
                self.mode = Mode::None;
            }
            Event::Usage { input, output } => {
                self.usage.0 += input;
                self.usage.1 += output;
            }
            Event::Log { msg } => {
                self.nl();
                self.out(&format!("{}\n", yellow(msg)));
            }
            Event::Error { msg } => {
                self.nl();
                self.out(&format!("{} {}\n", red("✖"), red(msg)));
            }
            Event::Done => self.nl(),
            _ => {}
        }
        let _ = std::io::stdout().flush();
    }
}

// ---------- @file mentions ----------
pub fn expand_mentions(text: &str, cwd: &std::path::Path) -> String {
    let re = Regex::new(r"(?:^|\s)@([^\s]+)").unwrap();
    let mut attached = vec![];
    for cap in re.captures_iter(text) {
        let p = crate::tools::resolve(cwd, &cap[1]);
        if p.is_file()
            && p.metadata().is_ok_and(|m| m.len() < 300_000)
            && let Ok(content) = std::fs::read_to_string(&p)
        {
            attached.push(format!("<file path=\"{}\">\n{content}\n</file>", crate::tools::rel(cwd, &p)));
        }
    }
    if attached.is_empty() { text.to_string() } else { format!("{text}\n\n{}", attached.join("\n\n")) }
}

// ---------- main loop ----------
pub struct Shared {
    pub rt: Runtime,
    pub agent: Arc<Mutex<Agent>>,
    pub bus: Bus,
    pub approvals: Approvals,
    pub cwd: std::path::PathBuf,
}

pub fn print_mode(s: &Shared, prompt: &str) {
    let cfg = s.rt.block_on(async { s.agent.lock().await.cfg.clone() });
    let mut r = Renderer::new(&cfg);
    r.show_code = false;
    r.show_thinking = false;
    run_turn(&s.rt, &s.agent, &s.bus, &s.approvals, expand_mentions(prompt, &s.cwd), &mut r, None);
    println!();
}

pub fn print_lines(lines: &[String]) {
    for l in lines {
        let styled = if l.starts_with('✓') {
            green(l)
        } else if l.starts_with("usage:") || l.starts_with("No key") {
            yellow(l)
        } else {
            l.to_string()
        };
        println!("  {styled}");
    }
}

pub fn run(s: Shared) -> Result<()> {
    #[cfg(windows)]
    let _ = crossterm::ansi_support::supports_ansi(); // enables VT processing on Windows consoles

    let cfg = s.rt.block_on(async { s.agent.lock().await.cfg.clone() });
    banner(&cfg, &s.cwd);
    std::fs::create_dir_all(home())?;
    let history = FileBackedHistory::with_file(2000, home().join("input_history.txt"))?;
    let mut editor = Reedline::create().with_history(Box::new(history)).with_validator(Box::new(Backslash));
    let mut approval_editor = Reedline::create();

    loop {
        let line = match editor.read_line(&RPrompt) {
            Ok(Signal::Success(l)) => l,
            Ok(Signal::CtrlC(_)) => continue,
            Ok(Signal::CtrlD) => break,
            Ok(_) => continue,
            Err(e) => {
                eprintln!("input error: {e}");
                break;
            }
        };
        let text = line.replace("\\r\n", "\n").replace("\\n", "\n");
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        if text == "/model" || text == "/provider" || text == "/models" {
            if let Err(e) = choose_model(&s, text == "/provider") {
                println!("  {}", red(&format!("✖ {e:#}")));
            }
            continue;
        }
        if text.starts_with('/') {
            let res = s.rt.block_on(async {
                let mut a = s.agent.lock().await;
                crate::commands::run(text, &mut a).await
            });
            match res {
                Ok(o) => {
                    print_lines(&o.lines);
                    if o.quit {
                        break;
                    }
                }
                Err(e) => println!("  {}", red(&format!("✖ {e:#}"))),
            }
            continue;
        }
        let cfg_now = s.rt.block_on(async { s.agent.lock().await.cfg.clone() });
        let mut r = Renderer::new(&cfg_now);
        run_turn(&s.rt, &s.agent, &s.bus, &s.approvals, expand_mentions(text, &s.cwd), &mut r, Some(&mut approval_editor));
        status_line(&s, r.usage);
    }
    Ok(())
}

fn fmt_k(n: u64) -> String {
    if n >= 1000 { format!("{:.1}k", n as f64 / 1000.0) } else { n.to_string() }
}

/// Dim one-line summary after each turn: model · context · tokens · session.
fn status_line(s: &Shared, usage: (u64, u64)) {
    let line = s.rt.block_on(async {
        let a = s.agent.lock().await;
        let model = a.cfg.resolve(None).map(|p| format!("{} · {}", p.name, p.model)).unwrap_or_default();
        let (used, window) = a.context_usage();
        let pct = used as f64 * 100.0 / window.max(1) as f64;
        let sid = a.session_id.as_deref().map(|s| &s[..8.min(s.len())]).unwrap_or("unsaved").to_string();
        format!(
            "  {model} · context {}/{} ({pct:.0}%) · {} in / {} out · session {sid}",
            fmt_k(used),
            fmt_k(window),
            fmt_k(usage.0),
            fmt_k(usage.1)
        )
    });
    println!("{}\n", gray(&line));
}

/// Interactive provider/model picker (`/model`, `/provider`): lists providers, then the
/// models that provider actually offers right now.
fn choose_model(s: &Shared, pick_provider: bool) -> Result<()> {
    use crate::picker::{Item, pick};
    let (mut cfg, client) = s.rt.block_on(async {
        let a = s.agent.lock().await;
        (a.cfg.clone(), a.client.clone())
    });

    let mut provider = cfg.provider.clone();
    if pick_provider {
        let names: Vec<String> = cfg.all_providers().keys().cloned().collect();
        let items: Vec<Item> = names
            .iter()
            .map(|n| {
                let r = cfg.resolve(Some(n)).ok();
                let has_key = r.as_ref().is_some_and(|r| !r.api_key.is_empty() || r.key_env.is_none());
                let model = r.map(|r| r.model).unwrap_or_default();
                Item { label: n.clone(), hint: format!("{} {model}", if has_key { "✓" } else { "· no key ·" }) }
            })
            .collect();
        let cur = names.iter().position(|n| *n == provider).unwrap_or(0);
        match pick("Select provider", &items, cur)? {
            Some(i) => provider = names[i].clone(),
            None => return Ok(()),
        }
    }

    let p = cfg.resolve(Some(&provider))?;
    if p.api_key.is_empty() && p.key_env.is_some() {
        cfg.provider = provider.clone();
        cfg.save()?;
        s.rt.block_on(async { s.agent.lock().await.cfg = cfg.clone() });
        println!("  {}", yellow(&format!("Switched to {provider}, but it has no API key. Run: /key {provider} <key>, then /model")));
        return Ok(());
    }
    println!("  {}", gray(&format!("fetching models from {provider}…")));
    let ids = match s.rt.block_on(crate::providers::list_models(&client, &p)) {
        Ok(ids) => ids,
        Err(e) => {
            println!("  {}", yellow(&format!("couldn't list models ({e:#}); set one with /model <id>")));
            return Ok(());
        }
    };
    // Hide models that can't chat (speech, embeddings, moderation, image…).
    const NOT_CHAT: [&str; 9] = ["whisper", "tts", "embed", "guard", "orpheus", "moderation", "dall-e", "image", "audio"];
    let mut ids: Vec<String> = ids.into_iter().filter(|id| !NOT_CHAT.iter().any(|x| id.to_lowercase().contains(x))).collect();
    if !ids.contains(&p.model) {
        ids.insert(0, p.model.clone());
    }
    let items: Vec<Item> = ids
        .iter()
        .map(|id| Item {
            label: id.clone(),
            hint: format!("{}{}", if *id == p.model { "current · " } else { "" }, crate::agent::context_window(id) / 1000).to_string()
                + "k ctx",
        })
        .collect();
    let cur = ids.iter().position(|m| *m == p.model).unwrap_or(0);
    let Some(i) = pick(&format!("Select model · {provider}"), &items, cur)? else { return Ok(()) };
    cfg.provider = provider.clone();
    cfg.models.insert(provider.clone(), ids[i].clone());
    cfg.save()?;
    s.rt.block_on(async {
        let mut a = s.agent.lock().await;
        a.cfg = cfg.clone();
        a.last_context = 0;
    });
    println!("  {} {provider} · {} {}", green("✓"), ids[i], gray("(conversation continues)"));
    Ok(())
}

/// Runs one user turn: spawns the agent, renders its events in order on this thread, and
/// answers approval requests inline.
fn run_turn(
    rt: &Runtime,
    agent: &Arc<Mutex<Agent>>,
    bus: &Bus,
    approvals: &Approvals,
    text: String,
    r: &mut Renderer,
    mut approval_editor: Option<&mut Reedline>,
) {
    let mut rx = bus.subscribe();
    let cancel = CancellationToken::new();
    let (a, c) = (agent.clone(), cancel.clone());
    rt.spawn(async move { a.lock().await.run(text, c).await });
    let c = cancel.clone();
    let ctrlc = rt.spawn(async move {
        while tokio::signal::ctrl_c().await.is_ok() {
            c.cancel();
        }
    });
    loop {
        let ev = match rx.blocking_recv() {
            Ok(ev) => ev,
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => break,
        };
        r.render(&ev);
        match &ev {
            Event::ApprovalRequest { id, .. } => {
                let d = match approval_editor.as_deref_mut() {
                    None => {
                        println!("  {}", gray("(denied automatically in -p mode; pass --auto to allow)"));
                        Decision::Deny
                    }
                    Some(ed) => match ed.read_line(&ApprovalPrompt) {
                        Ok(Signal::Success(ans)) => match ans.trim().to_lowercase().as_str() {
                            "" | "y" | "yes" => Decision::Allow,
                            "a" | "always" => Decision::Always,
                            _ => Decision::Deny,
                        },
                        _ => {
                            cancel.cancel();
                            Decision::Deny
                        }
                    },
                };
                r.at_start = true;
                approvals.resolve(id, d);
            }
            Event::Done => break,
            _ => {}
        }
    }
    ctrlc.abort();
}

fn banner(cfg: &Config, cwd: &std::path::Path) {
    let p = cfg.resolve(None);
    let model = p.as_ref().map(|p| format!("{} · {}", p.name, p.model)).unwrap_or_else(|e| e.to_string());
    // Claude-Code-style welcome box
    let rows = [
        format!("{} {}", paint("38;5;208", "✻"), bold(&format!("Welcome to Rustard v{}", env!("CARGO_PKG_VERSION")))),
        String::new(),
        gray("/help for commands · /model to pick a model · /resume to continue"),
        String::new(),
        gray(&format!("model: {model}")),
        gray(&format!("cwd:   {}", cwd.display())),
    ];
    let visible_len = |s: &str| {
        let re = Regex::new("\x1b\\[[0-9;]*m").unwrap();
        re.replace_all(s, "").chars().count()
    };
    let width = rows.iter().map(|r| visible_len(r)).max().unwrap_or(40).clamp(40, 100) + 2;
    println!();
    println!("{}", paint("38;5;208", &format!("╭{}╮", "─".repeat(width))));
    for r in &rows {
        let pad = width.saturating_sub(visible_len(r) + 1);
        println!("{} {r}{}{}", paint("38;5;208", "│"), " ".repeat(pad), paint("38;5;208", "│"));
    }
    println!("{}", paint("38;5;208", &format!("╰{}╯", "─".repeat(width))));
    println!("  {}", gray("Tips: @file attaches a file · end a line with \\ for a new line · Ctrl+C stops the agent"));
    if let Ok(p) = p
        && p.api_key.is_empty()
        && p.key_env.is_some()
    {
        println!("  {}", yellow(&format!("No API key for {0}. Set {1} or run: /key {0} <key>", p.name, p.key_env.unwrap_or_default())));
    }
    if cfg.auto_approve {
        println!("  {}", yellow("auto-approve is ON: writes and shell commands run without asking"));
    }
    println!();
}
