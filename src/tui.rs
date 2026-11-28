//! Full-screen terminal UI: file tree + context panel | chat | Code / Thoughts / Logs, with an
//! input box, a status bar, approval pop-ups and a help overlay.

use crate::agent::Agent;
use crate::events::{Decision, Event};
use crate::repl::{Shared, expand_mentions};
use crate::tools::rel;
use anyhow::Result;
use ratatui::crossterm::event::{self, Event as CEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Tabs};
use ratatui::{DefaultTerminal, Frame};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::TryRecvError;
use tokio_util::sync::CancellationToken;
use unicode_width::UnicodeWidthChar;

// ---------- palette ----------
const ACCENT: Color = Color::Rgb(232, 106, 51); // rust orange
const DIM: Color = Color::DarkGray;
const FG: Color = Color::Gray;

fn st(c: Color) -> Style {
    Style::default().fg(c)
}

// ---------- text wrapping ----------
fn wrap(s: &str, width: usize) -> Vec<String> {
    let s = s.replace('\t', "    ");
    if width < 4 {
        return vec![s];
    }
    let mut out = vec![];
    let mut cur = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if w + cw > width {
            // break at the last space if it's reasonably far along
            if let Some(sp) = cur.rfind(' ').filter(|&i| i > cur.len() / 2) {
                let rest = cur[sp + 1..].to_string();
                cur.truncate(sp);
                out.push(std::mem::take(&mut cur));
                cur = rest;
                w = cur.chars().map(|c| c.width().unwrap_or(0)).sum();
            } else {
                out.push(std::mem::take(&mut cur));
                w = 0;
            }
        }
        cur.push(ch);
        w += cw;
    }
    out.push(cur);
    out
}

struct SLine {
    text: String,
    style: Style,
}

fn sl(text: impl Into<String>, style: Style) -> SLine {
    SLine { text: text.into(), style }
}

/// Wraps styled logical lines to `width` and returns the visible window, honoring a
/// scroll offset measured from the bottom (0 = follow the newest output).
fn visible(lines: &[SLine], width: usize, height: usize, scroll: &mut usize) -> Vec<Line<'static>> {
    let mut wrapped: Vec<Line<'static>> = vec![];
    for l in lines {
        for part in wrap(&l.text, width) {
            wrapped.push(Line::from(Span::styled(part, l.style)));
        }
    }
    let total = wrapped.len();
    let max_scroll = total.saturating_sub(height);
    *scroll = (*scroll).min(max_scroll);
    let end = total - *scroll;
    let start = end.saturating_sub(height);
    wrapped.drain(start..end).collect()
}

// ---------- file tree ----------
struct TreeItem {
    path: PathBuf,
    name: String,
    depth: usize,
    is_dir: bool,
}

struct Tree {
    root: PathBuf,
    expanded: HashSet<PathBuf>,
    items: Vec<TreeItem>,
    sel: usize,
    offset: usize,
}

const SKIP: [&str; 6] = [".git", "target", "node_modules", "__pycache__", ".venv", ".rustard"];

impl Tree {
    fn new(root: PathBuf) -> Self {
        let mut t = Self { root, expanded: HashSet::new(), items: vec![], sel: 0, offset: 0 };
        t.rebuild();
        t
    }
    fn rebuild(&mut self) {
        let selected = self.items.get(self.sel).map(|i| i.path.clone());
        self.items.clear();
        let root = self.root.clone();
        self.walk(&root, 0);
        if let Some(p) = selected
            && let Some(i) = self.items.iter().position(|i| i.path == p)
        {
            self.sel = i;
        }
        self.sel = self.sel.min(self.items.len().saturating_sub(1));
    }
    fn walk(&mut self, dir: &Path, depth: usize) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<(bool, String, PathBuf)> = rd
            .filter_map(|e| e.ok())
            .filter(|e| !SKIP.contains(&e.file_name().to_string_lossy().as_ref()))
            .map(|e| (e.file_type().is_ok_and(|t| t.is_dir()), e.file_name().to_string_lossy().into_owned(), e.path()))
            .collect();
        entries.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.to_lowercase().cmp(&b.1.to_lowercase())));
        for (is_dir, name, path) in entries.into_iter().take(2000) {
            let open = is_dir && self.expanded.contains(&path);
            self.items.push(TreeItem { path: path.clone(), name, depth, is_dir });
            if open {
                self.walk(&path, depth + 1);
            }
        }
    }
    fn current(&self) -> Option<&TreeItem> {
        self.items.get(self.sel)
    }
    fn toggle(&mut self) {
        if let Some(it) = self.current()
            && it.is_dir
        {
            let p = it.path.clone();
            if !self.expanded.remove(&p) {
                self.expanded.insert(p);
            }
            self.rebuild();
        }
    }
    fn collapse_or_parent(&mut self) {
        let Some(it) = self.current() else { return };
        if it.is_dir && self.expanded.contains(&it.path) {
            let p = it.path.clone();
            self.expanded.remove(&p);
            self.rebuild();
            return;
        }
        let depth = it.depth;
        if depth == 0 {
            return;
        }
        if let Some(i) = self.items[..self.sel].iter().rposition(|x| x.is_dir && x.depth == depth - 1) {
            self.sel = i;
        }
    }
}

// ---------- chat / panes ----------
enum Item {
    User(String),
    Assistant(String),
    Thinking(usize),
    Tool { id: String, name: String, summary: String, ok: Option<bool>, brief: String },
    Info(String),
    Error(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Focus {
    Input,
    Files,
    Chat,
    Right,
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Code,
    Thoughts,
    Logs,
}

enum CodeMode {
    Empty,
    View,
    Writing,
    Editing { old: String },
}

struct Code {
    path: String,
    text: String,
    mode: CodeMode,
    stream_id: String,
    scroll: usize, // from bottom when streaming, from top when viewing
}

struct Approval {
    id: String,
    tool: String,
    summary: String,
    detail: String,
}

struct Status {
    provider: String,
    model: String,
    title: String,
    session: String,
    ctx: (u64, u64),
    pinned: Vec<PathBuf>,
    auto: bool,
    branch_len: usize,
}

struct App {
    cwd: PathBuf,
    focus: Focus,
    tab: Tab,
    show_files: bool,
    help: bool,
    input: Vec<char>,
    cursor: usize,
    input_hist: Vec<String>,
    hist_pos: Option<usize>,
    chat: Vec<Item>,
    chat_scroll: usize,
    thoughts: Vec<SLine>,
    thoughts_scroll: usize,
    logs: Vec<SLine>,
    logs_scroll: usize,
    code: Code,
    tree: Tree,
    approval: Option<Approval>,
    busy: bool,
    cancel: Option<CancellationToken>,
    status: Status,
    stale: bool,
    quit_armed: Option<Instant>,
    quit: bool,
    started: Instant,
}

fn fmt_k(n: u64) -> String {
    if n >= 1000 { format!("{:.1}k", n as f64 / 1000.0) } else { n.to_string() }
}

impl App {
    fn new(cwd: PathBuf) -> Self {
        Self {
            tree: Tree::new(cwd.clone()),
            cwd,
            focus: Focus::Input,
            tab: Tab::Code,
            show_files: true,
            help: false,
            input: vec![],
            cursor: 0,
            input_hist: vec![],
            hist_pos: None,
            chat: vec![Item::Info("Welcome to Rustard. Type a task, or /help for commands. F1 shows keys.".into())],
            chat_scroll: 0,
            thoughts: vec![],
            thoughts_scroll: 0,
            logs: vec![],
            logs_scroll: 0,
            code: Code { path: String::new(), text: String::new(), mode: CodeMode::Empty, stream_id: String::new(), scroll: 0 },
            approval: None,
            busy: false,
            cancel: None,
            status: Status {
                provider: String::new(),
                model: String::new(),
                title: String::new(),
                session: String::new(),
                ctx: (0, 1),
                pinned: vec![],
                auto: false,
                branch_len: 0,
            },
            stale: true,
            quit_armed: None,
            quit: false,
            started: Instant::now(),
        }
    }

    fn refresh(&mut self, a: &Agent) {
        if let Ok(p) = a.cfg.resolve(None) {
            self.status.provider = p.name;
            self.status.model = p.model;
        }
        self.status.title = a.title.clone();
        self.status.session = a.session_id.clone().unwrap_or_default();
        self.status.ctx = a.context_usage();
        self.status.pinned = a.pinned.clone();
        self.status.auto = a.cfg.auto_approve;
        self.status.branch_len = a.history.len();
        self.stale = false;
    }

    fn log(&mut self, text: impl Into<String>, style: Style) {
        let secs = self.started.elapsed().as_secs();
        self.logs.push(sl(format!("{:02}:{:02} {}", secs / 60, secs % 60, text.into()), style));
        if self.logs.len() > 5000 {
            self.logs.drain(..1000);
        }
    }

    fn info(&mut self, s: impl Into<String>) {
        self.chat.push(Item::Info(s.into()));
        self.chat_scroll = 0;
    }

    fn open_file(&mut self, path: &Path) {
        match std::fs::read(path) {
            Ok(bytes) if bytes.len() <= 2_000_000 => {
                self.code.text = String::from_utf8_lossy(&bytes).into_owned();
                self.code.path = rel(&self.cwd, path);
                self.code.mode = CodeMode::View;
                self.code.scroll = 0;
                self.tab = Tab::Code;
            }
            Ok(_) => self.info(format!("{} is too large to preview", rel(&self.cwd, path))),
            Err(e) => self.info(format!("cannot open {}: {e}", rel(&self.cwd, path))),
        }
    }

    fn on_event(&mut self, ev: Event) {
        match ev {
            Event::User { text } => {
                self.chat.push(Item::User(text));
                self.chat_scroll = 0;
            }
            Event::Step { step, provider, model } => {
                self.thoughts.push(sl(format!("── step {step} · {provider}/{model} ──"), st(ACCENT)));
                self.log(format!("step {step} → {provider}/{model}"), st(DIM));
            }
            Event::Text { delta } => match self.chat.last_mut() {
                Some(Item::Assistant(s)) => s.push_str(&delta),
                _ => self.chat.push(Item::Assistant(delta)),
            },
            Event::Thinking { delta } => {
                match self.thoughts.last_mut() {
                    Some(l) if l.style == st(FG) => l.text.push_str(&delta),
                    _ => self.thoughts.push(sl(delta.clone(), st(FG))),
                }
                match self.chat.last_mut() {
                    Some(Item::Thinking(n)) => *n += delta.len(),
                    _ => self.chat.push(Item::Thinking(delta.len())),
                }
            }
            Event::ToolStart { id, name } => {
                self.chat.push(Item::Tool { id, name: name.clone(), summary: String::new(), ok: None, brief: String::new() });
                self.log(format!("▶ {name}"), st(Color::Cyan));
            }
            Event::CodeStream { id, tool, path, delta, old } => {
                if self.code.stream_id != id {
                    self.code.stream_id = id;
                    self.code.path = path;
                    self.code.text.clear();
                    self.code.scroll = 0;
                    self.code.mode = if tool == "edit" { CodeMode::Editing { old: String::new() } } else { CodeMode::Writing };
                    self.tab = Tab::Code;
                }
                if let (Some(o), CodeMode::Editing { old }) = (old, &mut self.code.mode) {
                    *old = o;
                }
                self.code.text.push_str(&delta);
            }
            Event::ToolCall { id, name, summary, args } => {
                let found = self.chat.iter_mut().rev().find_map(|it| match it {
                    Item::Tool { id: tid, summary: s, .. } if *tid == id => Some(s),
                    _ => None,
                });
                match found {
                    Some(s) => *s = summary.clone(),
                    None => self.chat.push(Item::Tool { id, name: name.clone(), summary: summary.clone(), ok: None, brief: String::new() }),
                }
                let mut a = args.to_string();
                if a.len() > 300 {
                    a = format!("{}…", a.chars().take(300).collect::<String>());
                }
                self.log(format!("● {name}({summary}) {a}"), st(Color::Cyan));
            }
            Event::ToolOutput { id, chunk } => {
                self.log(format!("  │ {chunk}"), st(DIM));
                if let Some(Item::Tool { brief, .. }) =
                    self.chat.iter_mut().rev().find(|it| matches!(it, Item::Tool { id: t, .. } if *t == id))
                {
                    *brief = chunk.chars().take(200).collect();
                }
            }
            Event::ToolResult { id, name, ok, output } => {
                let first: Vec<&str> = output.lines().collect();
                let brief = if ok && name == "read_file" {
                    format!("read {} lines", first.len())
                } else {
                    first.first().map(|l| l.chars().take(200).collect()).unwrap_or_default()
                };
                if let Some(Item::Tool { ok: o, brief: b, .. }) =
                    self.chat.iter_mut().rev().find(|it| matches!(it, Item::Tool { id: t, .. } if *t == id))
                {
                    *o = Some(ok);
                    *b = brief;
                }
                let style = if ok { st(Color::Green) } else { st(Color::Red) };
                self.log(format!("{} {name}: {}", if ok { "✓" } else { "✖" }, first.first().unwrap_or(&"")), style);
                for l in first.iter().skip(1).take(40) {
                    self.log(format!("    {l}"), st(DIM));
                }
                if matches!(name.as_str(), "write_file" | "edit_file") {
                    if ok && !self.code.path.is_empty() {
                        let p = crate::tools::resolve(&self.cwd, &self.code.path);
                        self.open_file(&p);
                    }
                    self.tree.rebuild();
                }
                if name == "run_shell" {
                    self.tree.rebuild();
                }
            }
            Event::ApprovalRequest { id, tool, summary, detail, .. } => {
                self.approval = Some(Approval { id, tool, summary, detail });
            }
            Event::ApprovalResolved { id, decision } => {
                if self.approval.as_ref().is_some_and(|a| a.id == id) {
                    self.approval = None;
                }
                self.log(format!("approval: {decision:?}"), st(Color::Yellow));
            }
            Event::Usage { input, output } => {
                if input > 0 {
                    self.status.ctx.0 = input + output;
                }
                self.log(format!("tokens: {input} in · {output} out"), st(DIM));
            }
            Event::Log { msg } => {
                self.log(msg.clone(), st(Color::Yellow));
                self.info(msg);
            }
            Event::Error { msg } => {
                self.log(format!("error: {msg}"), st(Color::Red));
                self.chat.push(Item::Error(msg));
            }
            Event::FileDiff { path, added, removed, .. } => {
                self.log(format!("diff {path}: +{added} -{removed}"), st(Color::Green));
            }
            Event::Todos { items } => {
                for t in items {
                    let mark = match t.status.as_str() {
                        "completed" => "☒",
                        "in_progress" => "◐",
                        _ => "☐",
                    };
                    self.log(format!("{mark} {}", t.content), st(Color::Magenta));
                }
            }
            Event::Done => {
                self.busy = false;
                self.cancel = None;
                self.stale = true;
            }
        }
    }

    // ----- input -----
    fn input_text(&self) -> String {
        self.input.iter().collect()
    }
    fn set_input(&mut self, s: &str) {
        self.input = s.chars().collect();
        self.cursor = self.input.len();
    }
    fn insert(&mut self, c: char) {
        self.input.insert(self.cursor, c);
        self.cursor += 1;
    }
}

// ---------- drawing ----------
fn panel<'a>(title: &'a str, focused: bool) -> Block<'a> {
    let b = Block::bordered().border_type(BorderType::Rounded).border_style(if focused { st(ACCENT) } else { st(DIM) });
    if title.is_empty() {
        return b;
    }
    b.title(Span::styled(format!(" {title} "), if focused { st(ACCENT).add_modifier(Modifier::BOLD) } else { st(FG) }))
}

fn chat_lines(app: &App) -> Vec<SLine> {
    let mut out = vec![];
    for it in &app.chat {
        match it {
            Item::User(t) => {
                out.push(sl("", Style::default()));
                for (i, l) in t.lines().enumerate() {
                    let p = if i == 0 { "› " } else { "  " };
                    out.push(sl(format!("{p}{l}"), st(Color::Cyan).add_modifier(Modifier::BOLD)));
                }
            }
            Item::Assistant(t) => {
                let mut fence = false;
                for l in t.lines() {
                    if l.trim_start().starts_with("```") {
                        fence = !fence;
                        out.push(sl(l, st(DIM)));
                        continue;
                    }
                    let style = if fence {
                        st(Color::Yellow)
                    } else if l.starts_with('#') {
                        Style::default().fg(Color::White).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::White)
                    };
                    out.push(sl(l, style));
                }
            }
            Item::Thinking(n) => out.push(sl(format!("✻ thinking · {n} chars  (F3)"), st(DIM).add_modifier(Modifier::ITALIC))),
            Item::Tool { name, summary, ok, brief, .. } => {
                let (dot, c) = match ok {
                    None => ("◌", Color::Yellow),
                    Some(true) => ("●", Color::Green),
                    Some(false) => ("●", Color::Red),
                };
                out.push(sl(format!("{dot} {name}({summary})"), st(c)));
                if !brief.is_empty() {
                    out.push(sl(format!("  ⎿ {brief}"), if *ok == Some(false) { st(Color::Red) } else { st(DIM) }));
                }
            }
            Item::Info(t) => {
                for l in t.lines() {
                    out.push(sl(l, st(DIM)));
                }
            }
            Item::Error(t) => {
                for l in t.lines() {
                    out.push(sl(format!("✖ {l}"), st(Color::Red)));
                }
            }
        }
    }
    out
}

fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    let input_lines = app.input_text().split('\n').count().clamp(1, 6) as u16;
    let [main, input_area, status_area] =
        Layout::vertical([Constraint::Min(5), Constraint::Length(input_lines + 2), Constraint::Length(1)]).areas(area);

    let narrow = main.width < 100;
    let show_files = app.show_files && !narrow;
    let (files_area, chat_area, right_area) = if show_files {
        let [a, b, c] = Layout::horizontal([Constraint::Length(30), Constraint::Min(30), Constraint::Percentage(42)]).areas(main);
        (Some(a), b, c)
    } else {
        let [b, c] = Layout::horizontal([Constraint::Min(30), Constraint::Percentage(45)]).areas(main);
        (None, b, c)
    };

    if let Some(fa) = files_area {
        draw_files(f, app, fa);
    }

    // chat
    let block = panel(if app.busy { "Chat · working…" } else { "Chat" }, app.focus == Focus::Chat);
    let inner = block.inner(chat_area);
    let lines = chat_lines(app);
    let vis = visible(&lines, inner.width as usize, inner.height as usize, &mut app.chat_scroll);
    f.render_widget(Paragraph::new(vis).block(block), chat_area);

    draw_right(f, app, right_area);
    draw_input(f, app, input_area);
    draw_status(f, app, status_area);

    if let Some(ap) = &app.approval {
        draw_approval(f, ap, area);
    }
    if app.help {
        draw_help(f, area);
    }
}

fn draw_files(f: &mut Frame, app: &mut App, area: Rect) {
    let ctx_h = (app.status.pinned.len() as u16 + 4).min(10);
    let [tree_area, ctx_area] = Layout::vertical([Constraint::Min(5), Constraint::Length(ctx_h)]).areas(area);
    let root_name = app.cwd.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "files".into());
    let block = panel(&root_name, app.focus == Focus::Files);
    let inner = block.inner(tree_area);
    let h = inner.height as usize;
    let t = &mut app.tree;
    if t.sel < t.offset {
        t.offset = t.sel;
    } else if t.sel >= t.offset + h {
        t.offset = t.sel + 1 - h;
    }
    let pinned: HashSet<&PathBuf> = app.status.pinned.iter().collect();
    let lines: Vec<Line> = t
        .items
        .iter()
        .enumerate()
        .skip(t.offset)
        .take(h)
        .map(|(i, it)| {
            let icon = if it.is_dir { if t.expanded.contains(&it.path) { "▾ " } else { "▸ " } } else { "  " };
            let pin = if pinned.contains(&it.path) { "◆ " } else { "" };
            let mut style = if it.is_dir { st(Color::Blue) } else { st(FG) };
            if pinned.contains(&it.path) {
                style = st(Color::Magenta);
            }
            if i == t.sel {
                style = style.bg(Color::Rgb(50, 50, 60)).add_modifier(Modifier::BOLD);
            }
            Line::from(Span::styled(format!("{}{icon}{pin}{}", "  ".repeat(it.depth), it.name), style))
        })
        .collect();
    f.render_widget(Paragraph::new(lines).block(block), tree_area);

    // context panel
    let (used, window) = app.status.ctx;
    let pct = (used as f64 / window.max(1) as f64).min(1.0);
    let bar_w = (ctx_area.width as usize).saturating_sub(4).max(4);
    let filled = (pct * bar_w as f64).round() as usize;
    let bar_color = if pct > 0.8 {
        Color::Red
    } else if pct > 0.5 {
        Color::Yellow
    } else {
        Color::Green
    };
    let mut lines = vec![
        Line::from(vec![Span::styled("█".repeat(filled), st(bar_color)), Span::styled("░".repeat(bar_w - filled), st(DIM))]),
        Line::from(Span::styled(format!("{} / {} tokens · {:.0}%", fmt_k(used), fmt_k(window), pct * 100.0), st(FG))),
    ];
    if app.status.pinned.is_empty() {
        lines.push(Line::from(Span::styled("Space on a file pins it", st(DIM))));
    }
    for p in &app.status.pinned {
        lines.push(Line::from(Span::styled(format!("◆ {}", rel(&app.cwd, p)), st(Color::Magenta))));
    }
    f.render_widget(Paragraph::new(lines).block(panel("Context", false)), ctx_area);
}

fn draw_right(f: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == Focus::Right;
    let block = panel("", focused);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [tabs_area, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(inner);
    let idx = match app.tab {
        Tab::Code => 0,
        Tab::Thoughts => 1,
        Tab::Logs => 2,
    };
    let code_title = match app.code.mode {
        CodeMode::Writing => format!("Code · writing {}", app.code.path),
        CodeMode::Editing { .. } => format!("Code · editing {}", app.code.path),
        CodeMode::View => format!("Code · {}", app.code.path),
        CodeMode::Empty => "Code".into(),
    };
    let tabs = Tabs::new(vec![format!("F2 {code_title}"), "F3 Thoughts".to_string(), "F4 Logs".to_string()])
        .select(idx)
        .style(st(DIM))
        .highlight_style(st(ACCENT).add_modifier(Modifier::BOLD))
        .divider("│");
    f.render_widget(tabs, tabs_area);

    let w = body.width as usize;
    let h = body.height as usize;
    match app.tab {
        Tab::Thoughts => {
            if app.thoughts.is_empty() {
                let msg = "Reasoning streams here. Models without exposed reasoning (e.g. some Llama/GPT models) show nothing; try deepseek-reasoner, qwen, gpt-oss or Claude with /reasoning.";
                f.render_widget(
                    Paragraph::new(wrap(msg, w).into_iter().map(|s| Line::from(Span::styled(s, st(DIM)))).collect::<Vec<_>>()),
                    body,
                );
            } else {
                let vis = visible(&app.thoughts, w, h, &mut app.thoughts_scroll);
                f.render_widget(Paragraph::new(vis), body);
            }
        }
        Tab::Logs => {
            let vis = visible(&app.logs, w, h, &mut app.logs_scroll);
            f.render_widget(Paragraph::new(vis), body);
        }
        Tab::Code => draw_code(f, app, body),
    }
}

fn draw_code(f: &mut Frame, app: &mut App, body: Rect) {
    let h = body.height as usize;
    let c = &mut app.code;
    let mut lines: Vec<Line> = vec![];
    match &c.mode {
        CodeMode::Empty => {
            lines.push(Line::from(Span::styled("Code the agent writes appears here live, character by character.", st(DIM))));
            lines.push(Line::from(Span::styled("Open a file from the tree (Enter) to view it.", st(DIM))));
            f.render_widget(Paragraph::new(lines), body);
            return;
        }
        CodeMode::Editing { old } => {
            for l in old.lines() {
                lines.push(Line::from(Span::styled(format!("   - │ {l}"), st(Color::Red))));
            }
            for l in c.text.split('\n') {
                lines.push(Line::from(Span::styled(format!("   + │ {l}"), st(Color::Green))));
            }
        }
        CodeMode::Writing | CodeMode::View => {
            let gutter = st(DIM);
            let body_style = if matches!(c.mode, CodeMode::Writing) { st(Color::White) } else { st(FG) };
            for (i, l) in c.text.split('\n').enumerate() {
                lines.push(Line::from(vec![
                    Span::styled(format!("{:>4} │ ", i + 1), gutter),
                    Span::styled(l.replace('\t', "    "), body_style),
                ]));
            }
        }
    }
    let streaming = matches!(c.mode, CodeMode::Writing | CodeMode::Editing { .. });
    if streaming {
        if let Some(last) = lines.last_mut() {
            last.spans.push(Span::styled("▌", st(ACCENT)));
        }
        // follow the caret; `scroll` counts lines up from the bottom
        let total = lines.len();
        c.scroll = c.scroll.min(total.saturating_sub(h));
        let end = total - c.scroll;
        let start = end.saturating_sub(h);
        lines = lines.drain(start..end).collect();
    } else {
        let total = lines.len();
        c.scroll = c.scroll.min(total.saturating_sub(1));
        lines = lines.into_iter().skip(c.scroll).take(h).collect();
    }
    f.render_widget(Paragraph::new(lines), body);
}

fn draw_input(f: &mut Frame, app: &mut App, area: Rect) {
    let hint = if app.busy { "Ctrl+C stop" } else { "Enter send · Shift+Enter newline" };
    let block = panel("", app.focus == Focus::Input).title_bottom(Line::from(Span::styled(format!(" {hint} "), st(DIM))).right_aligned());
    let inner = block.inner(area);
    let text = app.input_text();
    let all: Vec<&str> = text.split('\n').collect();
    // cursor row/col
    let before: String = app.input[..app.cursor].iter().collect();
    let row = before.matches('\n').count();
    let col: usize = before.rsplit('\n').next().unwrap_or("").chars().map(|c| c.width().unwrap_or(0)).sum();
    let h = inner.height as usize;
    let first = row.saturating_sub(h.saturating_sub(1));
    let lines: Vec<Line> = all
        .iter()
        .enumerate()
        .skip(first)
        .take(h)
        .map(|(i, l)| {
            let p = if i == 0 { "› " } else { "  " };
            Line::from(vec![Span::styled(p, st(ACCENT)), Span::styled(l.to_string(), st(Color::White))])
        })
        .collect();
    f.render_widget(Paragraph::new(lines).block(block), area);
    if app.focus == Focus::Input && app.approval.is_none() && !app.help {
        let x = inner.x + 2 + col.min(inner.width.saturating_sub(3) as usize) as u16;
        let y = inner.y + (row - first) as u16;
        f.set_cursor_position((x, y));
    }
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    let s = &app.status;
    let (used, window) = s.ctx;
    let pct = used as f64 * 100.0 / window.max(1) as f64;
    let title: String = s.title.chars().take(32).collect();
    let sid = if s.session.is_empty() { "unsaved".to_string() } else { s.session[..8.min(s.session.len())].to_string() };
    let sep = Span::styled(" │ ", st(DIM));
    let mut spans = vec![
        Span::styled(" ▲ Rustard ", Style::default().fg(Color::Black).bg(ACCENT).add_modifier(Modifier::BOLD)),
        Span::raw(" "),
        Span::styled(format!("{}/{}", s.provider, s.model), st(Color::White)),
        sep.clone(),
        Span::styled(format!("{title} ({sid}, {} msgs)", s.branch_len), st(FG)),
        sep.clone(),
        Span::styled(format!("ctx {}/{} {:.0}%", fmt_k(used), fmt_k(window), pct), st(if pct > 80.0 { Color::Red } else { FG })),
        sep.clone(),
        Span::styled(if s.auto { "auto-approve ON" } else { "approvals on" }, st(if s.auto { Color::Yellow } else { DIM })),
    ];
    if app.busy {
        let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let i = (app.started.elapsed().as_millis() / 90) as usize % frames.len();
        spans.push(sep);
        spans.push(Span::styled(format!("{} working", frames[i]), st(ACCENT)));
    }
    spans.push(Span::styled("   F1 help", st(DIM)));
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width.saturating_sub(4));
    let h = h.min(area.height.saturating_sub(2));
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }
}

fn draw_approval(f: &mut Frame, ap: &Approval, area: Rect) {
    let lines_n = ap.detail.lines().count() as u16;
    let r = centered(area, 90, (lines_n + 6).clamp(8, 32));
    f.render_widget(Clear, r);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(st(Color::Yellow))
        .title(Span::styled(format!(" Allow {}? ", ap.tool), st(Color::Yellow).add_modifier(Modifier::BOLD)))
        .title_bottom(Line::from(vec![
            Span::styled(" [y] yes ", st(Color::Green).add_modifier(Modifier::BOLD)),
            Span::styled(" [n] no ", st(Color::Red).add_modifier(Modifier::BOLD)),
            Span::styled(" [a] always for this tool ", st(Color::Yellow)),
        ]));
    let mut lines =
        vec![Line::from(Span::styled(ap.summary.clone(), Style::default().fg(Color::White).add_modifier(Modifier::BOLD))), Line::from("")];
    for l in ap.detail.lines() {
        let s = if l.starts_with("+ ") {
            st(Color::Green)
        } else if l.starts_with("- ") {
            st(Color::Red)
        } else {
            st(FG)
        };
        lines.push(Line::from(Span::styled(l.to_string(), s)));
    }
    f.render_widget(Paragraph::new(lines).block(block), r);
}

fn draw_help(f: &mut Frame, area: Rect) {
    let keys = [
        ("Enter", "send message / run /command"),
        ("Shift+Enter, Ctrl+J", "new line in the input"),
        ("↑ / ↓ (input)", "previous / next prompt"),
        ("Tab / Shift+Tab", "move focus: input → files → chat → right pane"),
        ("Esc", "back to the input box / close this help"),
        ("PgUp / PgDn", "scroll chat (or the focused pane)"),
        ("F2 / F3 / F4", "Code · Thoughts · Logs tab"),
        ("F5", "show / hide the file tree"),
        ("Ctrl+C", "stop the agent · clear input · press twice to quit"),
        ("", ""),
        ("Files: ↑↓ / j k", "move"),
        ("Files: Enter / →", "open folder or preview file"),
        ("Files: ←", "collapse / go to parent"),
        ("Files: Space", "pin file into the context (sent every turn)"),
        ("Files: a", "insert @file into the input (attach once)"),
        ("Files: r", "refresh"),
        ("", ""),
        ("/help", "all slash commands (sessions, branches, providers…)"),
    ];
    let r = centered(area, 76, keys.len() as u16 + 4);
    f.render_widget(Clear, r);
    let lines: Vec<Line> = keys
        .iter()
        .map(|(k, d)| {
            Line::from(vec![
                Span::styled(format!(" {k:<22}"), st(ACCENT).add_modifier(Modifier::BOLD)),
                Span::styled(d.to_string(), st(FG)),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines).block(panel("Keys", true)), r);
}

// ---------- key handling ----------
impl App {
    fn scroll_up(&mut self, n: usize) {
        match (self.focus, self.tab) {
            (Focus::Right, Tab::Code) => {
                if matches!(self.code.mode, CodeMode::View) {
                    self.code.scroll = self.code.scroll.saturating_sub(n)
                } else {
                    self.code.scroll += n
                }
            }
            (Focus::Right, Tab::Thoughts) => self.thoughts_scroll += n,
            (Focus::Right, Tab::Logs) => self.logs_scroll += n,
            _ => self.chat_scroll += n,
        }
    }
    fn scroll_down(&mut self, n: usize) {
        match (self.focus, self.tab) {
            (Focus::Right, Tab::Code) => {
                if matches!(self.code.mode, CodeMode::View) {
                    self.code.scroll += n
                } else {
                    self.code.scroll = self.code.scroll.saturating_sub(n)
                }
            }
            (Focus::Right, Tab::Thoughts) => self.thoughts_scroll = self.thoughts_scroll.saturating_sub(n),
            (Focus::Right, Tab::Logs) => self.logs_scroll = self.logs_scroll.saturating_sub(n),
            _ => self.chat_scroll = self.chat_scroll.saturating_sub(n),
        }
    }
}

fn submit(app: &mut App, s: &Shared) {
    let text = app.input_text().trim().to_string();
    if text.is_empty() {
        return;
    }
    if app.input_hist.last() != Some(&text) {
        app.input_hist.push(text.clone());
    }
    app.hist_pos = None;
    app.set_input("");

    if text.starts_with('/') {
        let cmd = text.split_whitespace().next().unwrap_or("");
        match cmd {
            "/files" => {
                app.show_files = !app.show_files;
                return;
            }
            "/keys" => {
                app.help = true;
                return;
            }
            _ => {}
        }
        if app.busy {
            app.info("The agent is working; wait or press Ctrl+C to stop it first.");
            return;
        }
        app.chat.push(Item::User(text.clone()));
        let res = s.rt.block_on(async {
            let mut a = s.agent.lock().await;
            let r = crate::commands::run(&text, &mut a).await;
            (r, a.cwd.clone())
        });
        match res.0 {
            Ok(o) => {
                if o.quit {
                    app.quit = true;
                }
                app.info(o.lines.join("\n"));
                if let Some(r) = o.refill {
                    app.set_input(&r);
                }
            }
            Err(e) => app.chat.push(Item::Error(format!("{e:#}"))),
        }
        app.stale = true;
        app.chat_scroll = 0;
        return;
    }
    if app.busy {
        app.info("The agent is still working. Ctrl+C stops it.");
        app.set_input(&text);
        return;
    }
    let cancel = CancellationToken::new();
    app.cancel = Some(cancel.clone());
    app.busy = true;
    app.chat_scroll = 0;
    let agent = s.agent.clone();
    let full = expand_mentions(&text, &s.cwd);
    s.rt.spawn(async move { agent.lock().await.run(full, cancel).await });
}

fn with_agent<T>(app: &mut App, s: &Shared, f: impl FnOnce(&mut Agent) -> T) -> Option<T> {
    match s.agent.try_lock() {
        Ok(mut a) => {
            let r = f(&mut a);
            app.refresh(&a);
            Some(r)
        }
        Err(_) => {
            app.info("Can't change that while the agent is running.");
            None
        }
    }
}

fn on_key(app: &mut App, s: &Shared, k: KeyEvent, more_pending: bool) {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);

    if let Some(ap) = &app.approval {
        let d = match k.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => Some(Decision::Allow),
            KeyCode::Char('a') | KeyCode::Char('A') => Some(Decision::Always),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Some(Decision::Deny),
            KeyCode::Char('c') if ctrl => {
                if let Some(c) = &app.cancel {
                    c.cancel();
                }
                Some(Decision::Deny)
            }
            _ => None,
        };
        if let Some(d) = d {
            s.approvals.resolve(&ap.id, d);
            app.approval = None;
        }
        return;
    }
    if app.help {
        app.help = false;
        return;
    }

    // global keys
    match k.code {
        KeyCode::Char('c') if ctrl => {
            if let Some(c) = &app.cancel {
                c.cancel();
                app.info("Stopping…");
            } else if !app.input.is_empty() {
                app.set_input("");
            } else if app.quit_armed.is_some_and(|t| t.elapsed() < Duration::from_millis(1500)) {
                app.quit = true;
            } else {
                app.quit_armed = Some(Instant::now());
                app.info("Press Ctrl+C again to quit.");
            }
            return;
        }
        KeyCode::Char('d') | KeyCode::Char('q') if ctrl && app.input.is_empty() => {
            app.quit = true;
            return;
        }
        KeyCode::F(1) => {
            app.help = true;
            return;
        }
        KeyCode::F(2) => {
            app.tab = Tab::Code;
            return;
        }
        KeyCode::F(3) => {
            app.tab = Tab::Thoughts;
            return;
        }
        KeyCode::F(4) => {
            app.tab = Tab::Logs;
            return;
        }
        KeyCode::F(5) => {
            app.show_files = !app.show_files;
            if !app.show_files && app.focus == Focus::Files {
                app.focus = Focus::Input;
            }
            return;
        }
        KeyCode::Tab => {
            app.focus = match app.focus {
                Focus::Input if app.show_files => Focus::Files,
                Focus::Input | Focus::Files => Focus::Chat,
                Focus::Chat => Focus::Right,
                Focus::Right => Focus::Input,
            };
            return;
        }
        KeyCode::BackTab => {
            app.focus = match app.focus {
                Focus::Input => Focus::Right,
                Focus::Right => Focus::Chat,
                Focus::Chat if app.show_files => Focus::Files,
                Focus::Chat | Focus::Files => Focus::Input,
            };
            return;
        }
        KeyCode::Esc => {
            app.focus = Focus::Input;
            return;
        }
        KeyCode::PageUp => {
            app.scroll_up(10);
            return;
        }
        KeyCode::PageDown => {
            app.scroll_down(10);
            return;
        }
        _ => {}
    }

    match app.focus {
        Focus::Files => match k.code {
            KeyCode::Up | KeyCode::Char('k') => app.tree.sel = app.tree.sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                if app.tree.sel + 1 < app.tree.items.len() {
                    app.tree.sel += 1
                }
            }
            KeyCode::Home => app.tree.sel = 0,
            KeyCode::End => app.tree.sel = app.tree.items.len().saturating_sub(1),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if let Some(it) = app.tree.current() {
                    if it.is_dir {
                        app.tree.toggle();
                    } else {
                        let p = it.path.clone();
                        app.open_file(&p);
                    }
                }
            }
            KeyCode::Left | KeyCode::Char('h') => app.tree.collapse_or_parent(),
            KeyCode::Char(' ') => {
                if let Some(it) = app.tree.current().filter(|i| !i.is_dir) {
                    let p = it.path.clone();
                    let name = rel(&app.cwd, &p);
                    if let Some(pinned) = with_agent(app, s, |a| a.toggle_pin(&p)) {
                        app.info(if pinned { format!("◆ pinned {name} into context") } else { format!("unpinned {name}") });
                    }
                }
            }
            KeyCode::Char('a') => {
                if let Some(it) = app.tree.current() {
                    let r = rel(&app.cwd, &it.path);
                    let cur = app.input_text();
                    let sep = if cur.is_empty() || cur.ends_with(' ') { "" } else { " " };
                    app.set_input(&format!("{cur}{sep}@{r} "));
                    app.focus = Focus::Input;
                }
            }
            KeyCode::Char('r') => app.tree.rebuild(),
            _ => {}
        },
        Focus::Chat | Focus::Right => match k.code {
            KeyCode::Up | KeyCode::Char('k') => app.scroll_up(1),
            KeyCode::Down | KeyCode::Char('j') => app.scroll_down(1),
            KeyCode::Home => app.scroll_up(1_000_000),
            KeyCode::End => app.scroll_down(1_000_000),
            KeyCode::Left if app.focus == Focus::Right => {
                app.tab = match app.tab {
                    Tab::Code => Tab::Logs,
                    Tab::Thoughts => Tab::Code,
                    Tab::Logs => Tab::Thoughts,
                }
            }
            KeyCode::Right if app.focus == Focus::Right => {
                app.tab = match app.tab {
                    Tab::Code => Tab::Thoughts,
                    Tab::Thoughts => Tab::Logs,
                    Tab::Logs => Tab::Code,
                }
            }
            KeyCode::Char(c) if !ctrl => {
                app.focus = Focus::Input;
                app.insert(c);
            }
            _ => {}
        },
        Focus::Input => match k.code {
            KeyCode::Enter => {
                let newline = k.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) || more_pending;
                if newline { app.insert('\n') } else { submit(app, s) }
            }
            KeyCode::Char('j') if ctrl => app.insert('\n'),
            KeyCode::Char('u') if ctrl => {
                app.input.drain(..app.cursor);
                app.cursor = 0;
            }
            KeyCode::Char('a') if ctrl => app.cursor = 0,
            KeyCode::Char('e') if ctrl => app.cursor = app.input.len(),
            KeyCode::Char(c) if !ctrl => app.insert(c),
            KeyCode::Backspace => {
                if app.cursor > 0 {
                    app.cursor -= 1;
                    app.input.remove(app.cursor);
                }
            }
            KeyCode::Delete => {
                if app.cursor < app.input.len() {
                    app.input.remove(app.cursor);
                }
            }
            KeyCode::Left => app.cursor = app.cursor.saturating_sub(1),
            KeyCode::Right => app.cursor = (app.cursor + 1).min(app.input.len()),
            KeyCode::Home => {
                let before: String = app.input[..app.cursor].iter().collect();
                app.cursor = before.rfind('\n').map_or(0, |i| before[..i].chars().count() + 1);
            }
            KeyCode::End => {
                while app.cursor < app.input.len() && app.input[app.cursor] != '\n' {
                    app.cursor += 1;
                }
            }
            KeyCode::Up => {
                if app.input.contains(&'\n') || app.input_hist.is_empty() {
                    return;
                }
                let pos = match app.hist_pos {
                    None => app.input_hist.len() - 1,
                    Some(p) => p.saturating_sub(1),
                };
                app.hist_pos = Some(pos);
                let t = app.input_hist[pos].clone();
                app.set_input(&t);
            }
            KeyCode::Down => {
                if let Some(p) = app.hist_pos {
                    if p + 1 < app.input_hist.len() {
                        app.hist_pos = Some(p + 1);
                        let t = app.input_hist[p + 1].clone();
                        app.set_input(&t);
                    } else {
                        app.hist_pos = None;
                        app.set_input("");
                    }
                }
            }
            _ => {}
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn screen(app: &mut App, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| draw(f, app)).unwrap();
        let buf = t.backend().buffer().clone();
        (0..h).map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>() + "\n").collect()
    }

    #[test]
    fn renders_live_code_tree_and_approval() {
        let dir = std::env::current_dir().unwrap();
        let mut app = App::new(dir);
        app.status.provider = "groq".into();
        app.status.model = "openai/gpt-oss-120b".into();
        app.on_event(Event::User { text: "make hello".into() });
        app.on_event(Event::Thinking { delta: "Plan: write the file.".into() });
        app.on_event(Event::ToolStart { id: "c1".into(), name: "write_file".into() });
        app.on_event(Event::CodeStream {
            id: "c1".into(),
            tool: "write".into(),
            path: "hello.py".into(),
            delta: "print('hi')\nprint('there')".into(),
            old: None,
        });
        let s = screen(&mut app, 160, 40);
        if std::env::var_os("SHOW_SCREEN").is_some() {
            println!("{s}");
        }
        assert!(s.contains("writing hello.py"), "{s}");
        assert!(s.contains("print('there')"), "{s}");
        assert!(s.contains("› make hello"), "{s}");
        assert!(s.contains("src"), "file tree should list src/:\n{s}");
        assert!(s.contains("groq/openai/gpt-oss-120b"), "{s}");
        app.on_event(Event::ApprovalRequest {
            id: "c1".into(),
            tool: "write_file".into(),
            summary: "hello.py".into(),
            detail: "+ print('hi')".into(),
            hunks: vec![],
        });
        let s = screen(&mut app, 160, 40);
        assert!(s.contains("Allow write_file?"), "{s}");
        app.tab = Tab::Thoughts;
        app.approval = None;
        let s = screen(&mut app, 160, 40);
        assert!(s.contains("Plan: write the file."), "{s}");
        // narrow terminals hide the tree instead of breaking
        let s = screen(&mut app, 70, 20);
        assert!(s.contains("Rustard"), "{s}");
    }
}

// ---------- main loop ----------
pub fn run(s: Shared) -> Result<()> {
    let mut terminal: DefaultTerminal = ratatui::init();
    let res = main_loop(&mut terminal, &s);
    ratatui::restore();
    res
}

fn main_loop(terminal: &mut DefaultTerminal, s: &Shared) -> Result<()> {
    let mut app = App::new(s.cwd.clone());
    let mut rx = s.bus.subscribe();
    let mut queue: VecDeque<CEvent> = VecDeque::new();
    if let Ok(a) = s.agent.try_lock() {
        app.refresh(&a);
        if !a.history.is_empty() {
            app.info(format!("Resumed \"{}\" ({} messages). /tree shows branches.", a.title, a.history.len()));
            for m in a.history.iter().rev().take(40).collect::<Vec<_>>().into_iter().rev() {
                match m.role {
                    crate::message::Role::User => app.chat.push(Item::User(m.content.clone())),
                    crate::message::Role::Assistant if !m.content.is_empty() => app.chat.push(Item::Assistant(m.content.clone())),
                    _ => {}
                }
            }
        }
        if let Ok(p) = a.cfg.resolve(None)
            && p.api_key.is_empty()
            && p.key_env.is_some()
        {
            app.chat.push(Item::Error(format!("No API key for {0}. Run: /key {0} <key>", p.name)));
        }
    }
    loop {
        loop {
            match rx.try_recv() {
                Ok(ev) => app.on_event(ev),
                Err(TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        if app.stale
            && !app.busy
            && let Ok(a) = s.agent.try_lock()
        {
            app.refresh(&a);
        }
        terminal.draw(|f| draw(f, &mut app))?;
        if app.quit {
            if let Some(c) = &app.cancel {
                c.cancel();
            }
            return Ok(());
        }

        let ev = match queue.pop_front() {
            Some(e) => Some(e),
            None if event::poll(Duration::from_millis(33))? => Some(event::read()?),
            None => None,
        };
        let Some(ev) = ev else { continue };
        match ev {
            CEvent::Key(k) if k.kind == KeyEventKind::Press => {
                // Pasted text arrives as a burst of key events; an Enter followed immediately by
                // another key press is part of a paste, so it becomes a newline instead of send.
                let mut more = false;
                if k.code == KeyCode::Enter && queue.is_empty() {
                    while event::poll(Duration::ZERO)? {
                        let next = event::read()?;
                        if matches!(&next, CEvent::Key(n) if n.kind != KeyEventKind::Press) {
                            continue;
                        }
                        more = true;
                        queue.push_back(next);
                        break;
                    }
                }
                on_key(&mut app, s, k, more);
            }
            CEvent::Paste(text) => {
                for c in text.replace("\r\n", "\n").chars() {
                    app.insert(c);
                }
            }
            _ => {}
        }
    }
}
