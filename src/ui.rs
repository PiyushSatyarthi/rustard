//! The main terminal UI, in the style of Claude Code: the conversation scrolls normally in the
//! terminal (so scrollback, search and copy/paste keep working) while a small live area stays
//! pinned at the bottom: what's running right now, the input box, menus and a footer.
//!
//! Built on ratatui's inline viewport: finished output is committed above the viewport with
//! `insert_before`; the viewport is redrawn every frame.

use crate::agent::context_window;
use crate::diff::Hunk;
use crate::events::{Answer, Decision, Event};
use crate::repl::{Shared, expand_mentions};
use crate::tools::display_name;
use anyhow::Result;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, Event as CEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph};
use ratatui::{Terminal, TerminalOptions, Viewport};
use std::collections::{HashMap, VecDeque};
use std::io::Stdout;
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::TryRecvError;
use tokio_util::sync::CancellationToken;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

type Term = Terminal<CrosstermBackend<Stdout>>;

// ---------- palette ----------
const ORANGE: Color = Color::Rgb(215, 119, 87); // Claude-ish coral
const DIM: Color = Color::DarkGray;
const TEXT: Color = Color::Reset;
const OK: Color = Color::Rgb(78, 186, 101);
const BAD: Color = Color::Rgb(255, 107, 128);
const ADD_BG: Color = Color::Rgb(34, 64, 39);
const DEL_BG: Color = Color::Rgb(84, 34, 40);
const SUBTLE: Color = Color::Rgb(136, 136, 136);
const CODE: Color = Color::Rgb(177, 185, 249);

fn st(c: Color) -> Style {
    Style::default().fg(c)
}

const SLASH: &[(&str, &str)] = &[
    ("/model", "pick a model from the current provider"),
    ("/provider", "switch provider, then pick a model"),
    ("/resume", "resume a previous session in this project"),
    ("/sessions", "list sessions"),
    ("/new", "start a new conversation"),
    ("/rewind", "go back a turn (--files also reverts file edits)"),
    ("/tree", "show conversation branches"),
    ("/checkout", "switch to a branch"),
    ("/compact", "summarize older messages to free context"),
    ("/context", "context usage and pinned files"),
    ("/pin", "keep a file in context every turn"),
    ("/skills", "list skills · /skills store to browse"),
    ("/skill", "pin a skill into every request"),
    ("/ponytail", "toggle minimal-code mode"),
    ("/graphify", "build or query the code graph"),
    ("/search", "search all past conversations"),
    ("/undo", "revert the last file change"),
    ("/key", "save an API key"),
    ("/auto", "toggle auto-accept (shift+tab)"),
    ("/export", "save the conversation as Markdown"),
    ("/usage", "token usage"),
    ("/help", "all commands"),
    ("/exit", "quit"),
];

const VERBS: &[&str] = &["Thinking", "Working", "Pondering", "Tinkering", "Brewing", "Crafting", "Cooking", "Wrangling", "Untangling"];

// ---------- text layout ----------
type Seg = (String, Style);

/// Wraps styled segments to `width`, with `first`/`rest` prefixes (e.g. "⏺ " / "  ").
fn wrap_segs(segs: &[Seg], width: usize, first: &Seg, rest: &Seg) -> Vec<Line<'static>> {
    let width = width.max(10);
    let mut lines = vec![];
    let mut cur: Vec<Span<'static>> = vec![Span::styled(first.0.clone(), first.1)];
    let mut w = first.0.width();
    let mut buf = String::new();
    let mut buf_style = Style::default();
    let flush = |cur: &mut Vec<Span<'static>>, buf: &mut String, style: Style| {
        if !buf.is_empty() {
            cur.push(Span::styled(std::mem::take(buf), style));
        }
    };
    for (text, style) in segs {
        for ch in text.replace('\t', "    ").chars() {
            if ch == '\n' {
                flush(&mut cur, &mut buf, buf_style);
                lines.push(Line::from(std::mem::take(&mut cur)));
                cur.push(Span::styled(rest.0.clone(), rest.1));
                w = rest.0.width();
                continue;
            }
            let cw = ch.width().unwrap_or(0);
            if w + cw > width {
                flush(&mut cur, &mut buf, buf_style);
                lines.push(Line::from(std::mem::take(&mut cur)));
                cur.push(Span::styled(rest.0.clone(), rest.1));
                w = rest.0.width();
            }
            if *style != buf_style {
                flush(&mut cur, &mut buf, buf_style);
                buf_style = *style;
            }
            buf.push(ch);
            w += cw;
        }
    }
    flush(&mut cur, &mut buf, buf_style);
    lines.push(Line::from(cur));
    lines
}

fn plain(text: &str, style: Style, width: usize, first: &str, rest: &str, prefix_style: Style) -> Vec<Line<'static>> {
    wrap_segs(&[(text.to_string(), style)], width, &(first.to_string(), prefix_style), &(rest.to_string(), prefix_style))
}

/// Inline markdown: `code` and **bold**.
fn inline_md(line: &str, base: Style) -> Vec<Seg> {
    let mut out = vec![];
    let mut rest = line;
    while !rest.is_empty() {
        let tick = rest.find('`');
        let star = rest.find("**");
        match (tick, star) {
            (Some(t), s) if s.is_none_or(|s| t < s) => {
                if let Some(end) = rest[t + 1..].find('`') {
                    out.push((rest[..t].to_string(), base));
                    out.push((rest[t + 1..t + 1 + end].to_string(), st(CODE)));
                    rest = &rest[t + 2 + end..];
                    continue;
                }
                out.push((rest.to_string(), base));
                break;
            }
            (_, Some(s)) => {
                if let Some(end) = rest[s + 2..].find("**") {
                    out.push((rest[..s].to_string(), base));
                    out.push((rest[s + 2..s + 2 + end].to_string(), base.add_modifier(Modifier::BOLD)));
                    rest = &rest[s + 4 + end..];
                    continue;
                }
                out.push((rest.to_string(), base));
                break;
            }
            _ => {
                out.push((rest.to_string(), base));
                break;
            }
        }
    }
    out
}

fn diff_lines(hunks: &[Hunk], width: usize, max: usize) -> Vec<Line<'static>> {
    let mut out = vec![];
    let mut shown = 0;
    let total: usize = hunks.iter().map(|h| h.lines.len()).sum();
    for (i, h) in hunks.iter().enumerate() {
        // "@@ -a,b +c,d @@"
        let nums: Vec<usize> =
            h.header.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).filter_map(|s| s.parse().ok()).collect();
        let (mut o, mut n) = (nums.first().copied().unwrap_or(1), nums.get(2).copied().unwrap_or(1));
        // context lines before the change start earlier than the header's change start
        let ctx_before = h.lines.iter().take_while(|l| l.starts_with(' ')).count();
        o = o.saturating_sub(ctx_before);
        n = n.saturating_sub(ctx_before);
        if i > 0 {
            out.push(Line::from(Span::styled("        ⋮", st(DIM))));
        }
        for l in &h.lines {
            if shown >= max {
                out.push(Line::from(Span::styled(format!("        … +{} lines", total - shown), st(DIM))));
                return out;
            }
            shown += 1;
            let (sign, body) = l.split_at(1.min(l.len()));
            let (num, style) = match sign {
                "-" => {
                    o += 1;
                    (o - 1, Style::default().bg(DEL_BG))
                }
                "+" => {
                    n += 1;
                    (n - 1, Style::default().bg(ADD_BG))
                }
                _ => {
                    o += 1;
                    n += 1;
                    (n - 1, st(SUBTLE))
                }
            };
            let text = format!("{num:>6} {} {body}", if sign == " " { " " } else { sign });
            let text: String = text.chars().take(width.saturating_sub(1)).collect();
            let pad = width.saturating_sub(1).saturating_sub(text.width());
            let shown_text = if sign == " " { text } else { format!("{text}{}", " ".repeat(pad)) };
            out.push(Line::from(vec![Span::raw("  "), Span::styled(shown_text, style)]));
        }
    }
    out
}

// ---------- state ----------
struct ToolView {
    name: String,
    summary: String,
    code_path: String,
    code: String,
    old: Option<String>,
    output: VecDeque<String>,
    output_total: usize,
    diff: Option<(String, usize, usize, Vec<Hunk>)>,
}

struct ApprovalView {
    id: String,
    tool: String,
    summary: String,
    detail: String,
    hunks: Vec<Hunk>,
    sel: usize,
    review: Option<(usize, Vec<bool>)>,
}

enum PickKind {
    Provider,
    Model(String),
}

struct Picker {
    title: String,
    items: Vec<(String, String)>,
    filter: String,
    sel: usize,
    kind: PickKind,
}

impl Picker {
    fn matches(&self) -> Vec<usize> {
        let f = self.filter.to_lowercase();
        (0..self.items.len())
            .filter(|&i| f.is_empty() || self.items[i].0.to_lowercase().contains(&f) || self.items[i].1.to_lowercase().contains(&f))
            .collect()
    }
}

struct Status {
    provider: String,
    model: String,
    ctx: (u64, u64),
    auto: bool,
    session: String,
    skills: Vec<String>,
}

struct App {
    width: u16,
    input: Vec<char>,
    cursor: usize,
    hist: Vec<String>,
    hist_pos: Option<usize>,
    commits: Vec<Line<'static>>,
    // streaming text
    text_buf: String,
    text_started: bool,
    in_fence: bool,
    think_buf: String,
    think_started: bool,
    show_thinking: bool,
    // turn state
    busy: bool,
    cancel: Option<CancellationToken>,
    turn_start: Instant,
    turn_tokens: u64,
    verb: &'static str,
    tools: HashMap<String, ToolView>,
    tool_order: Vec<String>,
    approval: Option<ApprovalView>,
    picker: Option<Picker>,
    menu_sel: usize,
    menu_hidden_for: Option<String>,
    queue: VecDeque<String>,
    status: Status,
    stale: bool,
    quit_armed: Option<Instant>,
    esc_armed: Option<Instant>,
    quit: bool,
    files: Option<Vec<String>>,
    tick: u64,
    todos: Vec<crate::events::TodoItem>,
}

impl App {
    fn new(width: u16, show_thinking: bool) -> Self {
        Self {
            width,
            input: vec![],
            cursor: 0,
            hist: load_history(),
            hist_pos: None,
            commits: vec![],
            text_buf: String::new(),
            text_started: false,
            in_fence: false,
            think_buf: String::new(),
            think_started: false,
            show_thinking,
            busy: false,
            cancel: None,
            turn_start: Instant::now(),
            turn_tokens: 0,
            verb: VERBS[0],
            tools: HashMap::new(),
            tool_order: vec![],
            approval: None,
            picker: None,
            menu_sel: 0,
            menu_hidden_for: None,
            queue: VecDeque::new(),
            status: Status {
                provider: String::new(),
                model: String::new(),
                ctx: (0, 1),
                auto: false,
                session: String::new(),
                skills: vec![],
            },
            stale: true,
            quit_armed: None,
            esc_armed: None,
            quit: false,
            files: None,
            tick: 0,
            todos: vec![],
        }
    }

    fn w(&self) -> usize {
        self.width as usize
    }

    fn commit(&mut self, lines: Vec<Line<'static>>) {
        self.commits.extend(lines);
    }

    fn blank(&mut self) {
        self.commits.push(Line::from(""));
    }

    fn note(&mut self, text: &str, color: Color) {
        let w = self.w();
        for (i, l) in text.lines().enumerate() {
            let first = if i == 0 { "  ⎿  " } else { "     " };
            let lines = plain(l, st(color), w, first, "     ", st(DIM));
            self.commit(lines);
        }
    }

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
        self.hist_pos = None;
    }

    // ----- streaming text -----
    fn commit_text_line(&mut self, line: &str) {
        let w = self.w();
        let first = if self.text_started { "  " } else { "⏺ " };
        self.text_started = true;
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            self.in_fence = !self.in_fence;
            let l = plain(line, st(DIM), w, first, "  ", st(TEXT));
            self.commit(l);
            return;
        }
        let segs = if self.in_fence {
            vec![(line.to_string(), st(CODE))]
        } else if trimmed.starts_with('#') {
            vec![(trimmed.trim_start_matches('#').trim().to_string(), Style::default().add_modifier(Modifier::BOLD))]
        } else {
            inline_md(line, st(TEXT))
        };
        let l = wrap_segs(&segs, w, &(first.to_string(), st(TEXT)), &("  ".to_string(), st(TEXT)));
        self.commit(l);
    }

    fn flush_text(&mut self, all: bool) {
        while let Some(i) = self.text_buf.find('\n') {
            let line: String = self.text_buf.drain(..=i).collect();
            let line = line.trim_end_matches(['\n', '\r']).to_string();
            if !self.text_started && line.trim().is_empty() {
                continue;
            }
            self.commit_text_line(&line);
        }
        if all && !self.text_buf.trim().is_empty() {
            let line = std::mem::take(&mut self.text_buf);
            self.commit_text_line(&line);
        }
        if all {
            self.text_buf.clear();
            if self.text_started {
                self.blank();
            }
            self.text_started = false;
            self.in_fence = false;
        }
    }

    fn flush_think(&mut self, all: bool) {
        let w = self.w();
        let style = st(DIM).add_modifier(Modifier::ITALIC);
        while let Some(i) = self.think_buf.find('\n') {
            let line: String = self.think_buf.drain(..=i).collect();
            let line = line.trim_end().to_string();
            if self.show_thinking && !(line.is_empty() && !self.think_started) {
                let first = if self.think_started { "  " } else { "✻ " };
                self.think_started = true;
                let l = plain(&line, style, w, first, "  ", st(DIM));
                self.commit(l);
            }
        }
        if all {
            let rest = std::mem::take(&mut self.think_buf);
            if self.show_thinking && !rest.trim().is_empty() {
                let first = if self.think_started { "  " } else { "✻ " };
                let l = plain(rest.trim_end(), style, w, first, "  ", st(DIM));
                self.commit(l);
                self.think_started = true;
            }
            if self.think_started {
                self.blank();
            }
            self.think_started = false;
        }
    }

    // ----- events -----
    fn on_event(&mut self, ev: Event) {
        match ev {
            Event::User { .. } => {}
            Event::Step { .. } => {}
            Event::Text { delta } => {
                if !self.think_buf.is_empty() || self.think_started {
                    self.flush_think(true);
                }
                self.text_buf.push_str(&delta);
                self.flush_text(false);
            }
            Event::Thinking { delta } => {
                self.verb = "Thinking";
                self.think_buf.push_str(&delta);
                self.flush_think(false);
            }
            Event::ToolStart { id, name } => {
                self.flush_think(true);
                self.flush_text(true);
                self.tools.insert(
                    id.clone(),
                    ToolView {
                        name,
                        summary: String::new(),
                        code_path: String::new(),
                        code: String::new(),
                        old: None,
                        output: VecDeque::new(),
                        output_total: 0,
                        diff: None,
                    },
                );
                self.tool_order.push(id);
            }
            Event::CodeStream { id, path, delta, old, .. } => {
                if let Some(t) = self.tools.get_mut(&id) {
                    t.code_path = path;
                    if old.is_some() {
                        t.old = old;
                    }
                    t.code.push_str(&delta);
                }
            }
            Event::ToolCall { id, name, summary, .. } => {
                self.flush_think(true);
                self.flush_text(true);
                let t = self.tools.entry(id.clone()).or_insert_with(|| ToolView {
                    name: name.clone(),
                    summary: String::new(),
                    code_path: String::new(),
                    code: String::new(),
                    old: None,
                    output: VecDeque::new(),
                    output_total: 0,
                    diff: None,
                });
                t.summary = summary;
                if !self.tool_order.contains(&id) {
                    self.tool_order.push(id);
                }
            }
            Event::ToolOutput { id, chunk } => {
                if let Some(t) = self.tools.get_mut(&id) {
                    t.output.push_back(chunk);
                    t.output_total += 1;
                    if t.output.len() > 5 {
                        t.output.pop_front();
                    }
                }
            }
            Event::Todos { items } => {
                self.flush_think(true);
                self.flush_text(true);
                let w = self.w();
                let head = vec![("Update Todos".to_string(), Style::default().add_modifier(Modifier::BOLD))];
                let l = wrap_segs(&head, w, &("⏺ ".into(), st(OK)), &("  ".into(), st(TEXT)));
                self.commit(l);
                for (i, t) in items.iter().enumerate() {
                    let (mark, style) = match t.status.as_str() {
                        "completed" => ("☒ ", st(DIM).add_modifier(Modifier::CROSSED_OUT)),
                        "in_progress" => ("☐ ", Style::default().add_modifier(Modifier::BOLD)),
                        _ => ("☐ ", st(TEXT)),
                    };
                    let first = if i == 0 { "  ⎿  " } else { "     " };
                    let segs = vec![(mark.to_string(), st(if t.status == "completed" { OK } else { TEXT })), (t.content.clone(), style)];
                    let l = wrap_segs(&segs, w, &(first.into(), st(DIM)), &("       ".into(), st(DIM)));
                    self.commit(l);
                }
                self.blank();
                self.todos = items;
            }
            Event::FileDiff { id, path, added, removed, hunks } => {
                if let Some(t) = self.tools.get_mut(&id) {
                    t.diff = Some((path, added, removed, hunks));
                }
            }
            Event::ToolResult { id, name, ok, output } => {
                let t = self.tools.remove(&id);
                self.tool_order.retain(|x| *x != id);
                self.commit_tool(&name, t, ok, &output);
            }
            Event::ApprovalRequest { id, tool, summary, detail, hunks } => {
                self.flush_think(true);
                self.flush_text(true);
                self.approval = Some(ApprovalView { id, tool, summary, detail, hunks, sel: 0, review: None });
            }
            Event::ApprovalResolved { id, .. } => {
                if self.approval.as_ref().is_some_and(|a| a.id == id) {
                    self.approval = None;
                }
            }
            Event::Usage { input, output } => {
                self.turn_tokens += output;
                if input > 0 {
                    self.status.ctx.0 = input + output;
                }
            }
            Event::Log { msg } => {
                self.flush_text(true);
                self.note(&msg, SUBTLE);
            }
            Event::Error { msg } => {
                self.flush_think(true);
                self.flush_text(true);
                let w = self.w();
                for (i, l) in msg.lines().enumerate() {
                    let lines = plain(l, st(BAD), w, if i == 0 { "⏺ " } else { "  " }, "  ", st(BAD));
                    self.commit(lines);
                }
                self.blank();
            }
            Event::Done => {
                self.flush_think(true);
                self.flush_text(true);
                for id in std::mem::take(&mut self.tool_order) {
                    if let Some(t) = self.tools.remove(&id) {
                        let name = t.name.clone();
                        self.commit_tool(&name, Some(t), false, "Interrupted");
                    }
                }
                self.busy = false;
                self.cancel = None;
                self.approval = None;
                self.stale = true;
            }
        }
    }

    fn commit_tool(&mut self, name: &str, t: Option<ToolView>, ok: bool, output: &str) {
        if name == "todo_write" && ok {
            return; // already shown as a checklist by the Todos event
        }
        let w = self.w();
        let summary = t.as_ref().map(|t| t.summary.clone()).unwrap_or_default();
        let dot = st(if ok { OK } else { BAD });
        let head =
            vec![(display_name(name).to_string(), Style::default().add_modifier(Modifier::BOLD)), (format!("({summary})"), st(TEXT))];
        let lines = wrap_segs(&head, w, &("⏺ ".into(), dot), &("  ".into(), st(TEXT)));
        self.commit(lines);
        let out_lines: Vec<&str> = output.lines().collect();
        if !ok {
            let body: Vec<&str> = out_lines.iter().take(6).copied().collect();
            self.note(&body.join("\n"), BAD);
            self.blank();
            return;
        }
        match name {
            "write_file" | "edit_file" => {
                if let Some((path, added, removed, hunks)) = t.and_then(|t| t.diff) {
                    let msg = if name == "write_file" && removed == 0 {
                        format!("Wrote {added} lines to {path}")
                    } else {
                        format!(
                            "Updated {path} with {added} addition{} and {removed} removal{}",
                            if added == 1 { "" } else { "s" },
                            if removed == 1 { "" } else { "s" }
                        )
                    };
                    self.note(&msg, SUBTLE);
                    let d = diff_lines(&hunks, w, 30);
                    self.commit(d);
                } else {
                    self.note(out_lines.first().unwrap_or(&""), SUBTLE);
                }
            }
            "read_file" => {
                let n = out_lines.iter().filter(|l| l.contains('\t')).count();
                self.note(&format!("Read {n} lines"), SUBTLE);
            }
            "run_shell" => {
                let body: Vec<&str> = out_lines.iter().skip(1).copied().filter(|l| !l.trim().is_empty()).collect();
                let code = out_lines.first().copied().unwrap_or("");
                let failed = !code.ends_with(": 0") && code.starts_with("exit code");
                if body.is_empty() || body == ["(no output)"] {
                    self.note(&format!("({code})"), if failed { BAD } else { SUBTLE });
                } else {
                    let tail: Vec<&str> = body.iter().rev().take(5).rev().copied().collect();
                    let mut text = tail.join("\n");
                    if body.len() > 5 {
                        text = format!("… +{} lines\n{text}", body.len() - 5);
                    }
                    if failed {
                        text.push_str(&format!("\n({code})"));
                    }
                    self.note(&text, if failed { BAD } else { SUBTLE });
                }
            }
            "glob" | "grep" => {
                let n = out_lines.iter().filter(|l| !l.starts_with('…') && !l.starts_with("No ")).count();
                let more = out_lines
                    .last()
                    .filter(|l| l.starts_with('…'))
                    .map(|l| format!(" ({})", l.trim_start_matches("… ")))
                    .unwrap_or_default();
                let what = if name == "glob" { "files" } else { "matches" };
                self.note(&format!("Found {n} {what}{more}"), SUBTLE);
            }
            "list_dir" => self.note(&format!("Listed {} entries", out_lines.len()), SUBTLE),
            "shell_output" => {
                let body: Vec<&str> = out_lines.iter().skip(1).copied().collect();
                let head = out_lines.first().copied().unwrap_or("");
                let tail: Vec<&str> = body.iter().rev().take(6).rev().copied().collect();
                let mut text = head.to_string();
                if !tail.is_empty() {
                    text.push('\n');
                    if body.len() > 6 {
                        text.push_str(&format!("… +{} lines\n", body.len() - 6));
                    }
                    text.push_str(&tail.join("\n"));
                }
                self.note(&text, SUBTLE);
            }
            "use_skill" => self.note(&format!("Loaded skill {summary}"), SUBTLE),
            _ => {
                let first: String = out_lines.first().unwrap_or(&"").chars().take(200).collect();
                self.note(&first, SUBTLE);
            }
        }
        self.blank();
    }

    // ----- menus -----
    fn menu(&self) -> Vec<(String, String)> {
        if self.picker.is_some() || self.approval.is_some() {
            return vec![];
        }
        let text = self.input_text();
        if self.menu_hidden_for.as_deref() == Some(&text) {
            return vec![];
        }
        if text.starts_with('/') && !text.contains(' ') && !text.contains('\n') {
            return SLASH
                .iter()
                .filter(|(c, _)| c.starts_with(&text) && *c != text)
                .map(|(c, d)| (c.to_string(), d.to_string()))
                .take(8)
                .collect();
        }
        // @file completion for the word under the cursor
        let before: String = self.input[..self.cursor].iter().collect();
        if let Some(word) = before.rsplit(char::is_whitespace).next().filter(|w| w.starts_with('@')) {
            let q = word[1..].to_lowercase().replace('\\', "/");
            if let Some(files) = &self.files {
                return files.iter().filter(|f| f.to_lowercase().contains(&q)).take(8).map(|f| (format!("@{f}"), String::new())).collect();
            }
        }
        vec![]
    }

    fn accept_menu(&mut self, item: &str) {
        let before: String = self.input[..self.cursor].iter().collect();
        let after: String = self.input[self.cursor..].iter().collect();
        let start = before.rfind(char::is_whitespace).map(|i| i + 1).unwrap_or(0);
        let new = format!("{}{item} {after}", &before[..start]);
        self.set_input(&new);
        self.cursor = before[..start].chars().count() + item.chars().count() + 1;
        self.menu_sel = 0;
    }
}

fn history_path() -> std::path::PathBuf {
    crate::config::home().join("prompt_history.txt")
}

fn load_history() -> Vec<String> {
    std::fs::read_to_string(history_path())
        .map(|s| s.lines().map(|l| l.replace("\\n", "\n")).filter(|l| !l.is_empty()).collect())
        .unwrap_or_default()
}

fn save_history(h: &[String]) {
    let tail = &h[h.len().saturating_sub(500)..];
    let text: Vec<String> = tail.iter().map(|l| l.replace('\n', "\\n")).collect();
    let _ = std::fs::write(history_path(), text.join("\n"));
}

// ---------- drawing ----------
fn spinner(tick: u64) -> &'static str {
    const F: [&str; 10] = ["·", "✢", "✳", "✶", "✻", "✽", "✻", "✶", "✳", "✢"];
    F[(tick / 3) as usize % F.len()]
}

fn fmt_k(n: u64) -> String {
    if n >= 1000 { format!("{:.1}k", n as f64 / 1000.0) } else { n.to_string() }
}

/// Builds the live area as lines; returns (lines, cursor position within them).
fn live_lines(app: &App) -> (Vec<Line<'static>>, Option<(u16, u16)>) {
    let w = app.w();
    let mut out: Vec<Line<'static>> = vec![];

    // running tools
    for id in &app.tool_order {
        let Some(t) = app.tools.get(id) else { continue };
        let blink = if (app.tick / 8).is_multiple_of(2) { st(TEXT) } else { st(DIM) };
        let summary = if t.summary.is_empty() { t.code_path.clone() } else { t.summary.clone() };
        let head =
            vec![(display_name(&t.name).to_string(), Style::default().add_modifier(Modifier::BOLD)), (format!("({summary})"), st(TEXT))];
        out.extend(wrap_segs(&head, w, &("⏺ ".into(), blink), &("  ".into(), st(TEXT))));
        if !t.code.is_empty() || t.old.is_some() {
            let mut code_lines: Vec<Line<'static>> = vec![];
            if let Some(old) = &t.old {
                for l in old.lines().take(4) {
                    let s: String = format!("     - {l}").chars().take(w - 1).collect();
                    code_lines.push(Line::from(Span::styled(s, Style::default().bg(DEL_BG))));
                }
            }
            let all: Vec<&str> = t.code.split('\n').collect();
            let n = all.len();
            for (i, l) in all.iter().enumerate().skip(n.saturating_sub(8)) {
                let mark = if t.old.is_some() { "+" } else { " " };
                let mut s: String = format!("{:>5} {mark} {l}", i + 1).chars().take(w.saturating_sub(2)).collect();
                if i + 1 == n {
                    s.push('▌');
                }
                let style = if t.old.is_some() { Style::default().bg(ADD_BG) } else { st(SUBTLE) };
                code_lines.push(Line::from(Span::styled(s, style)));
            }
            out.extend(code_lines);
        }
        for l in &t.output {
            let s: String = format!("  ⎿  {l}").chars().take(w - 1).collect();
            out.push(Line::from(Span::styled(s, st(DIM))));
        }
    }

    // partially streamed text / thinking line
    if !app.text_buf.is_empty() {
        let first = if app.text_started { "  " } else { "⏺ " };
        let mut l = plain(&app.text_buf, st(TEXT), w, first, "  ", st(TEXT));
        let keep = l.len().saturating_sub(3);
        out.extend(l.drain(keep..));
    } else if !app.think_buf.is_empty() && app.show_thinking {
        let first = if app.think_started { "  " } else { "✻ " };
        let mut l = plain(&app.think_buf, st(DIM).add_modifier(Modifier::ITALIC), w, first, "  ", st(DIM));
        let keep = l.len().saturating_sub(2);
        out.extend(l.drain(keep..));
    }

    if app.busy && app.approval.is_none() {
        let secs = app.turn_start.elapsed().as_secs();
        let tokens = if app.turn_tokens > 0 { format!(" · ↓ {} tokens", fmt_k(app.turn_tokens)) } else { String::new() };
        let doing = app.todos.iter().find(|t| t.status == "in_progress").map(|t| t.content.clone());
        let label = doing.unwrap_or_else(|| app.verb.to_string());
        let label: String = label.chars().take(w.saturating_sub(40).max(10)).collect();
        out.push(Line::from(vec![
            Span::styled(format!("{} {label}… ", spinner(app.tick)), st(ORANGE)),
            Span::styled(format!("({secs}s{tokens} · esc to interrupt)"), st(DIM)),
        ]));
    }
    if !app.queue.is_empty() {
        for q in &app.queue {
            let s: String = format!("  ⏸ queued: {}", q.replace('\n', " ")).chars().take(w - 1).collect();
            out.push(Line::from(Span::styled(s, st(DIM))));
        }
    }
    if !out.is_empty() {
        out.push(Line::from(""));
    }

    let mut cursor = None;
    if let Some(a) = &app.approval {
        out.extend(approval_lines(a, w));
    } else if let Some(p) = &app.picker {
        out.extend(picker_lines(p, w));
    } else {
        // input box
        let inner = w.saturating_sub(4).max(10);
        let text = app.input_text();
        let mut rows: Vec<String> = vec![];
        let mut cur_row = 0;
        let mut cur_col = 0;
        let mut row = String::new();
        let mut row_w = 0;
        for (i, ch) in app.input.iter().enumerate() {
            if i == app.cursor {
                cur_row = rows.len();
                cur_col = row_w;
            }
            if *ch == '\n' {
                rows.push(std::mem::take(&mut row));
                row_w = 0;
                continue;
            }
            let cw = ch.width().unwrap_or(0);
            if row_w + cw > inner {
                rows.push(std::mem::take(&mut row));
                row_w = 0;
            }
            row.push(*ch);
            row_w += cw;
        }
        if app.cursor >= app.input.len() {
            cur_row = rows.len();
            cur_col = row_w;
        }
        rows.push(row);
        let first_visible = cur_row.saturating_sub(7);
        let border = st(Color::Rgb(100, 100, 100));
        out.push(Line::from(Span::styled(format!("╭{}╮", "─".repeat(w.saturating_sub(2))), border)));
        let box_top = out.len();
        for (i, r) in rows.iter().enumerate().skip(first_visible).take(8) {
            let prefix = if i == 0 { "> " } else { "  " };
            let content = if text.is_empty() && i == 0 {
                Span::styled(if app.busy { "Type to queue a message…" } else { "Try \"explain this repo\" or /model" }, st(DIM))
            } else {
                Span::styled(r.clone(), st(TEXT))
            };
            let used = prefix.width() + if text.is_empty() { content.content.width() } else { r.width() };
            let pad = w.saturating_sub(2).saturating_sub(used + 1);
            out.push(Line::from(vec![
                Span::styled("│ ", border),
                Span::styled(prefix, st(TEXT)),
                content,
                Span::raw(" ".repeat(pad)),
                Span::styled("│", border),
            ]));
        }
        out.push(Line::from(Span::styled(format!("╰{}╯", "─".repeat(w.saturating_sub(2))), border)));
        cursor = Some(((4 + cur_col) as u16, (box_top + cur_row - first_visible) as u16));

        // completion menu
        let menu = app.menu();
        for (i, (c, d)) in menu.iter().enumerate() {
            let sel = i == app.menu_sel.min(menu.len().saturating_sub(1));
            let style = if sel { st(ORANGE).add_modifier(Modifier::BOLD) } else { st(SUBTLE) };
            out.push(Line::from(vec![Span::styled(format!("  {c:<16}"), style), Span::styled(format!(" {d}"), st(DIM))]));
        }
    }

    // footer
    let s = &app.status;
    let left = if s.auto {
        Span::styled("  ⏵⏵ auto-accept edits on (shift+tab to cycle)", st(Color::Rgb(175, 135, 255)))
    } else if !s.skills.is_empty() {
        Span::styled(format!("  ◆ {}  · ? for shortcuts", s.skills.join(", ")), st(DIM))
    } else {
        Span::styled("  ? for shortcuts", st(DIM))
    };
    let pct = s.ctx.0 * 100 / s.ctx.1.max(1);
    let ctx_style = if pct >= 80 {
        st(BAD)
    } else if pct >= 50 {
        st(Color::Yellow)
    } else {
        st(DIM)
    };
    let right_model = format!("{} · {}", s.provider, s.model);
    let right_ctx = format!(" · {pct}% context ");
    let used = left.content.width() + right_model.width() + right_ctx.width();
    let pad = w.saturating_sub(used + 1);
    out.push(Line::from(vec![left, Span::raw(" ".repeat(pad)), Span::styled(right_model, st(DIM)), Span::styled(right_ctx, ctx_style)]));
    (out, cursor)
}

fn approval_lines(a: &ApprovalView, w: usize) -> Vec<Line<'static>> {
    let border = st(Color::Rgb(100, 100, 100));
    let mut body: Vec<Line<'static>> = vec![];
    let title = match a.tool.as_str() {
        "write_file" => "Create or overwrite file",
        "edit_file" => "Edit file",
        "run_shell" => "Run command",
        _ => "Allow tool",
    };
    body.push(Line::from(Span::styled(title.to_string(), Style::default().add_modifier(Modifier::BOLD))));
    body.push(Line::from(Span::styled(a.summary.clone(), st(SUBTLE))));
    body.push(Line::from(""));
    if let Some((i, sel)) = &a.review {
        let h = &a.hunks[*i];
        body.push(Line::from(Span::styled(
            format!("Change {} of {} · {} accepted so far", i + 1, a.hunks.len(), sel.iter().filter(|b| **b).count()),
            st(ORANGE),
        )));
        body.extend(diff_lines(std::slice::from_ref(h), w.saturating_sub(4), 14));
        body.push(Line::from(""));
        body.push(Line::from(vec![
            Span::styled("Apply this change?  ", Style::default()),
            Span::styled("y", st(OK).add_modifier(Modifier::BOLD)),
            Span::styled(" yes  ", st(SUBTLE)),
            Span::styled("n", st(BAD).add_modifier(Modifier::BOLD)),
            Span::styled(" no  ", st(SUBTLE)),
            Span::styled("esc", st(DIM)),
            Span::styled(" back", st(SUBTLE)),
        ]));
    } else {
        if !a.hunks.is_empty() {
            body.extend(diff_lines(&a.hunks, w.saturating_sub(4), 14));
        } else {
            for l in a.detail.lines().take(8) {
                body.extend(plain(l, st(TEXT), w.saturating_sub(4), "  ", "  ", st(TEXT)));
            }
        }
        body.push(Line::from(""));
        let q = match a.tool.as_str() {
            "run_shell" => "Do you want to run this command?".to_string(),
            "write_file" => "Do you want to write this file?".to_string(),
            "edit_file" => "Do you want to make this edit?".to_string(),
            t => format!("Allow {t}?"),
        };
        body.push(Line::from(q));
        for (i, opt) in approval_options(a).iter().enumerate() {
            let sel = i == a.sel;
            let mark = if sel { "❯ " } else { "  " };
            let style = if sel { st(ORANGE).add_modifier(Modifier::BOLD) } else { st(TEXT) };
            body.push(Line::from(Span::styled(format!("{mark}{}. {opt}", i + 1), style)));
        }
    }
    let mut out = vec![Line::from(Span::styled(format!("╭{}╮", "─".repeat(w.saturating_sub(2))), border))];
    for l in body {
        let lw = l.width();
        let mut spans = vec![Span::styled("│ ", border)];
        spans.extend(l.spans);
        spans.push(Span::raw(" ".repeat(w.saturating_sub(3).saturating_sub(lw + 1))));
        spans.push(Span::styled("│", border));
        out.push(Line::from(spans));
    }
    out.push(Line::from(Span::styled(format!("╰{}╯", "─".repeat(w.saturating_sub(2))), border)));
    out
}

fn approval_options(a: &ApprovalView) -> Vec<String> {
    let mut v = vec!["Yes".to_string(), format!("Yes, and don't ask again for {} this session", display_name(&a.tool))];
    if a.hunks.len() > 1 {
        v.push(format!("Review each change ({} hunks)", a.hunks.len()));
    }
    v.push("No, and tell Rustard what to do differently (esc)".to_string());
    v
}

fn picker_lines(p: &Picker, w: usize) -> Vec<Line<'static>> {
    let mut out = vec![];
    let border = st(Color::Rgb(100, 100, 100));
    out.push(Line::from(Span::styled(format!("╭{}╮", "─".repeat(w.saturating_sub(2))), border)));
    let hint = if p.filter.is_empty() {
        "type to filter · ↑↓ · enter to select · esc to cancel".to_string()
    } else {
        format!("filter: {}", p.filter)
    };
    let mut rows = vec![Line::from(vec![
        Span::styled(p.title.clone(), Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(format!("   {hint}"), st(DIM)),
    ])];
    let m = p.matches();
    let sel = p.sel.min(m.len().saturating_sub(1));
    let start = sel.saturating_sub(9);
    for (row, &i) in m.iter().enumerate().skip(start).take(10) {
        let (label, hint) = &p.items[i];
        let s = row == sel;
        rows.push(Line::from(vec![
            Span::styled(if s { "❯ " } else { "  " }, st(ORANGE)),
            Span::styled(label.clone(), if s { st(ORANGE).add_modifier(Modifier::BOLD) } else { st(TEXT) }),
            Span::styled(format!("  {hint}"), st(DIM)),
        ]));
    }
    if m.is_empty() {
        rows.push(Line::from(Span::styled("  (no matches)", st(DIM))));
    } else if m.len() > 10 {
        rows.push(Line::from(Span::styled(format!("  {} more…", m.len() - 10), st(DIM))));
    }
    for l in rows {
        let lw = l.width();
        let mut spans = vec![Span::styled("│ ", border)];
        spans.extend(l.spans);
        spans.push(Span::raw(" ".repeat(w.saturating_sub(3).saturating_sub(lw + 1))));
        spans.push(Span::styled("│", border));
        out.push(Line::from(spans));
    }
    out.push(Line::from(Span::styled(format!("╰{}╯", "─".repeat(w.saturating_sub(2))), border)));
    out
}

// ---------- terminal plumbing ----------
fn new_term(height: u16) -> Result<Term> {
    Ok(Terminal::with_options(CrosstermBackend::new(std::io::stdout()), TerminalOptions { viewport: Viewport::Inline(height) })?)
}

struct Screen {
    term: Term,
    height: u16,
    area: Rect,
}

impl Screen {
    fn set_height(&mut self, h: u16) -> Result<()> {
        if h == self.height {
            return Ok(());
        }
        self.term.clear()?;
        self.term.set_cursor_position(Position::new(0, self.area.y))?;
        self.term = new_term(h)?;
        self.height = h;
        self.area = self.term.draw(|_| {})?.area;
        Ok(())
    }

    fn commit(&mut self, lines: Vec<Line<'static>>) -> Result<()> {
        for chunk in lines.chunks(200) {
            let n = chunk.len() as u16;
            let width = self.area.width.max(1);
            self.term.insert_before(n, |buf| {
                for (i, l) in chunk.iter().enumerate() {
                    buf.set_line(0, i as u16, l, width);
                }
            })?;
        }
        Ok(())
    }
}

// ---------- input handling ----------
fn refresh_status(app: &mut App, a: &crate::agent::Agent) {
    if let Ok(p) = a.cfg.resolve(None) {
        app.status.provider = p.name;
        app.status.model = p.model;
    }
    app.status.ctx = a.context_usage();
    app.status.auto = a.cfg.auto_approve;
    app.status.session = a.session_id.clone().unwrap_or_default();
    app.status.skills = a.active_skills.clone();
    app.show_thinking = a.cfg.show_thinking;
    app.stale = false;
}

fn start_turn(app: &mut App, s: &Shared, text: String) {
    let w = app.w();
    let lines = wrap_segs(&[(text.clone(), st(SUBTLE))], w, &("> ".into(), st(SUBTLE)), &("  ".into(), st(SUBTLE)));
    app.commit(lines);
    app.blank();
    let cancel = CancellationToken::new();
    app.cancel = Some(cancel.clone());
    app.busy = true;
    app.turn_start = Instant::now();
    app.turn_tokens = 0;
    app.verb = VERBS[(app.turn_start.elapsed().as_nanos() as usize + app.hist.len()) % VERBS.len()];
    let agent = s.agent.clone();
    let full = expand_mentions(&text, &s.cwd);
    s.rt.spawn(async move { agent.lock().await.run(full, cancel).await });
}

fn open_model_picker(app: &mut App, s: &Shared, provider: Option<String>) {
    let res = s.rt.block_on(async {
        let a = s.agent.lock().await;
        let prov = provider.unwrap_or_else(|| a.cfg.provider.clone());
        let p = a.cfg.resolve(Some(&prov))?;
        let ids = crate::providers::list_models(&a.client, &p).await;
        anyhow::Ok((p, ids))
    });
    match res {
        Err(e) => app.note(&format!("{e:#}"), BAD),
        Ok((p, Err(e))) => app.note(&format!("couldn't list {} models: {e:#}\nSet one directly with /model <id>", p.name), BAD),
        Ok((p, Ok(ids))) => {
            const NOT_CHAT: [&str; 9] = ["whisper", "tts", "embed", "guard", "orpheus", "moderation", "dall-e", "image", "audio"];
            let mut ids: Vec<String> = ids.into_iter().filter(|id| !NOT_CHAT.iter().any(|x| id.to_lowercase().contains(x))).collect();
            if !ids.contains(&p.model) {
                ids.insert(0, p.model.clone());
            }
            let sel = ids.iter().position(|m| *m == p.model).unwrap_or(0);
            let items = ids
                .into_iter()
                .map(|id| {
                    let hint = format!("{}{}k context", if id == p.model { "current · " } else { "" }, context_window(&id) / 1000);
                    (id, hint)
                })
                .collect();
            app.picker = Some(Picker {
                title: format!("Select model · {}", p.name),
                items,
                filter: String::new(),
                sel,
                kind: PickKind::Model(p.name),
            });
        }
    }
}

fn open_provider_picker(app: &mut App, s: &Shared) {
    let items: Vec<(String, String)> = s.rt.block_on(async {
        let a = s.agent.lock().await;
        a.cfg
            .all_providers()
            .keys()
            .map(|n| {
                let r = a.cfg.resolve(Some(n)).ok();
                let key = r.as_ref().is_some_and(|r| !r.api_key.is_empty() || r.key_env.is_none());
                let cur = if *n == a.cfg.provider { "current · " } else { "" };
                (n.clone(), format!("{cur}{}{}", if key { "" } else { "no key · " }, r.map(|r| r.model).unwrap_or_default()))
            })
            .collect()
    });
    let sel = items.iter().position(|(_, h)| h.starts_with("current")).unwrap_or(0);
    app.picker = Some(Picker { title: "Select provider".into(), items, filter: String::new(), sel, kind: PickKind::Provider });
}

fn picked(app: &mut App, s: &Shared, label: String, kind: PickKind) {
    match kind {
        PickKind::Provider => {
            let has_key = s.rt.block_on(async {
                let mut a = s.agent.lock().await;
                a.cfg.provider = label.clone();
                let _ = a.cfg.save();
                a.last_context = 0;
                a.cfg.resolve(None).is_ok_and(|p| !p.api_key.is_empty() || p.key_env.is_none())
            });
            if has_key {
                open_model_picker(app, s, Some(label));
            } else {
                app.note(&format!("Switched to {label}, but it has no API key yet. Run /key {label} <key>"), Color::Yellow);
            }
        }
        PickKind::Model(provider) => {
            s.rt.block_on(async {
                let mut a = s.agent.lock().await;
                a.cfg.provider = provider.clone();
                a.cfg.models.insert(provider.clone(), label.clone());
                let _ = a.cfg.save();
                a.last_context = 0;
            });
            app.note(&format!("Set model to {provider} · {label} (conversation continues)"), OK);
            app.blank();
        }
    }
    app.stale = true;
}

fn submit(app: &mut App, s: &Shared) {
    let text = app.input_text().trim().to_string();
    if text.is_empty() {
        return;
    }
    if app.hist.last() != Some(&text) {
        app.hist.push(text.clone());
        save_history(&app.hist);
    }
    app.hist_pos = None;
    app.set_input("");

    if !text.starts_with('/') {
        if app.busy {
            app.queue.push_back(text);
        } else {
            start_turn(app, s, text);
        }
        return;
    }
    let cmd = text.split_whitespace().next().unwrap_or("");
    let has_arg = text.split_whitespace().nth(1).is_some();
    if app.busy && cmd != "/exit" {
        app.note("Rustard is working; press esc to interrupt before running commands.", Color::Yellow);
        return;
    }
    let w = app.w();
    let echo = plain(&text, st(SUBTLE), w, "> ", "  ", st(SUBTLE));
    app.commit(echo);
    match (cmd, has_arg) {
        ("/model", false) | ("/models", _) => return open_model_picker(app, s, None),
        ("/provider", false) | ("/providers", _) => return open_provider_picker(app, s),
        ("/exit", _) | ("/quit", _) => {
            app.quit = true;
            return;
        }
        ("/thinking", _) => {
            let v = s.rt.block_on(async {
                let mut a = s.agent.lock().await;
                a.cfg.show_thinking = !a.cfg.show_thinking;
                let _ = a.cfg.save();
                a.cfg.show_thinking
            });
            app.show_thinking = v;
            app.note(&format!("Showing reasoning: {}", if v { "on" } else { "off" }), SUBTLE);
            app.blank();
            return;
        }
        _ => {}
    }
    let res = s.rt.block_on(async {
        let mut a = s.agent.lock().await;
        crate::commands::run(&text, &mut a).await
    });
    match res {
        Ok(o) => {
            if !o.lines.is_empty() {
                app.note(&o.lines.join("\n"), SUBTLE);
            }
            app.blank();
            if o.quit {
                app.quit = true;
            }
            if let Some(r) = o.refill {
                app.set_input(&r);
            }
            if let Some(p) = o.submit {
                start_turn(app, s, p);
            }
        }
        Err(e) => {
            app.note(&format!("{e:#}"), BAD);
            app.blank();
        }
    }
    app.stale = true;
}

fn answer_approval(app: &mut App, s: &Shared, decision: Decision, hunks: Option<Vec<bool>>) {
    if let Some(a) = app.approval.take() {
        if decision == Decision::Deny {
            app.note("Denied. Tell Rustard what to do instead.", Color::Yellow);
        }
        s.approvals.answer(&a.id, Answer { decision, hunks });
    }
}

fn on_key(app: &mut App, s: &Shared, k: KeyEvent, more_pending: bool) {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let shift = k.modifiers.contains(KeyModifiers::SHIFT);

    // Ctrl+C: interrupt → clear → quit
    if ctrl && k.code == KeyCode::Char('c') {
        if app.approval.is_some() {
            answer_approval(app, s, Decision::Deny, None);
        }
        if let Some(c) = &app.cancel {
            c.cancel();
            app.queue.clear();
        } else if app.picker.take().is_some() {
        } else if !app.input.is_empty() {
            app.set_input("");
        } else if app.quit_armed.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            app.quit = true;
        } else {
            app.quit_armed = Some(Instant::now());
            app.note("Press Ctrl+C again to exit", DIM);
        }
        return;
    }
    if ctrl && k.code == KeyCode::Char('d') && app.input.is_empty() && !app.busy {
        app.quit = true;
        return;
    }

    // approval dialog
    if let Some(a) = &mut app.approval {
        if let Some((i, sel)) = &mut a.review {
            match k.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => sel.push(true),
                KeyCode::Char('n') | KeyCode::Char('N') => sel.push(false),
                KeyCode::Esc => {
                    a.review = None;
                    return;
                }
                _ => return,
            }
            *i += 1;
            if *i >= a.hunks.len() {
                let chosen = sel.clone();
                let n = chosen.iter().filter(|b| **b).count();
                let total = chosen.len();
                answer_approval(app, s, if n == 0 { Decision::Deny } else { Decision::Allow }, Some(chosen));
                if n > 0 {
                    app.note(&format!("Applying {n} of {total} changes"), SUBTLE);
                }
            }
            return;
        }
        let opts = approval_options(a);
        let n = opts.len();
        let review_idx = if a.hunks.len() > 1 { Some(2) } else { None };
        let choose = |idx: usize| -> (Option<Decision>, bool) {
            if idx == 0 {
                (Some(Decision::Allow), false)
            } else if idx == 1 {
                (Some(Decision::Always), false)
            } else if Some(idx) == review_idx {
                (None, true)
            } else {
                (Some(Decision::Deny), false)
            }
        };
        let pick = match k.code {
            KeyCode::Up => {
                a.sel = a.sel.saturating_sub(1);
                None
            }
            KeyCode::Down | KeyCode::Tab => {
                a.sel = (a.sel + 1).min(n - 1);
                None
            }
            KeyCode::Enter => Some(a.sel),
            KeyCode::Esc => Some(n - 1),
            KeyCode::Char(c) if c.is_ascii_digit() => c.to_digit(10).map(|d| d as usize).filter(|d| *d >= 1 && *d <= n).map(|d| d - 1),
            KeyCode::Char('y') => Some(0),
            KeyCode::Char('n') => Some(n - 1),
            _ => None,
        };
        if let Some(idx) = pick {
            match choose(idx) {
                (_, true) => a.review = Some((0, vec![])),
                (Some(d), _) => answer_approval(app, s, d, None),
                _ => {}
            }
        }
        return;
    }

    // picker
    if let Some(p) = &mut app.picker {
        let m = p.matches();
        match k.code {
            KeyCode::Esc => app.picker = None,
            KeyCode::Up => p.sel = p.sel.saturating_sub(1),
            KeyCode::Down => p.sel = (p.sel + 1).min(m.len().saturating_sub(1)),
            KeyCode::PageUp => p.sel = p.sel.saturating_sub(10),
            KeyCode::PageDown => p.sel = (p.sel + 10).min(m.len().saturating_sub(1)),
            KeyCode::Backspace => {
                p.filter.pop();
                p.sel = 0;
            }
            KeyCode::Char(c) => {
                p.filter.push(c);
                p.sel = 0;
            }
            KeyCode::Enter => {
                if let Some(&i) = m.get(p.sel.min(m.len().saturating_sub(1))) {
                    let label = p.items[i].0.clone();
                    let kind = std::mem::replace(&mut p.kind, PickKind::Provider);
                    app.picker = None;
                    picked(app, s, label, kind);
                }
            }
            _ => {}
        }
        return;
    }

    let menu = app.menu();
    match k.code {
        KeyCode::Esc => {
            if let Some(c) = &app.cancel {
                c.cancel();
                app.queue.clear();
            } else if !menu.is_empty() {
                app.menu_hidden_for = Some(app.input_text());
            } else if !app.input.is_empty() {
                if app.esc_armed.is_some_and(|t| t.elapsed() < Duration::from_millis(800)) {
                    app.set_input("");
                } else {
                    app.esc_armed = Some(Instant::now());
                }
            }
        }
        KeyCode::BackTab => match s.agent.try_lock() {
            Ok(mut a) => {
                a.cfg.auto_approve = !a.cfg.auto_approve;
                refresh_status(app, &a);
            }
            Err(_) => app.note("Can't switch modes while Rustard is working.", Color::Yellow),
        },
        KeyCode::Tab if !menu.is_empty() => {
            let item = menu[app.menu_sel.min(menu.len() - 1)].0.clone();
            app.accept_menu(&item);
        }
        KeyCode::Up if !menu.is_empty() => app.menu_sel = app.menu_sel.saturating_sub(1),
        KeyCode::Down if !menu.is_empty() => app.menu_sel = (app.menu_sel + 1).min(menu.len() - 1),
        KeyCode::Enter => {
            if shift || k.modifiers.contains(KeyModifiers::ALT) || more_pending {
                app.insert('\n');
            } else if app.cursor > 0 && app.input[app.cursor - 1] == '\\' {
                app.input.remove(app.cursor - 1);
                app.cursor -= 1;
                app.insert('\n');
            } else if !menu.is_empty() {
                let item = menu[app.menu_sel.min(menu.len() - 1)].0.clone();
                if item.starts_with('/') {
                    app.set_input(&item);
                    submit(app, s);
                } else {
                    app.accept_menu(&item);
                }
            } else {
                submit(app, s);
            }
        }
        KeyCode::Char('j') if ctrl => app.insert('\n'),
        KeyCode::Char('u') if ctrl => {
            app.input.drain(..app.cursor);
            app.cursor = 0;
        }
        KeyCode::Char('a') if ctrl => app.cursor = 0,
        KeyCode::Char('e') if ctrl => app.cursor = app.input.len(),
        KeyCode::Char('w') if ctrl => {
            let mut i = app.cursor;
            while i > 0 && app.input[i - 1] == ' ' {
                i -= 1;
            }
            while i > 0 && app.input[i - 1] != ' ' {
                i -= 1;
            }
            app.input.drain(i..app.cursor);
            app.cursor = i;
        }
        KeyCode::Char('?') if app.input.is_empty() => {
            let help = "enter send · shift+enter or \\ newline · esc interrupt · esc esc clear input\n\
↑↓ prompt history · tab complete · / commands · @ attach a file · shift+tab auto-accept\n\
ctrl+c stop / clear / exit · ctrl+d exit · /model pick a model · /help all commands";
            app.note(help, SUBTLE);
            app.blank();
        }
        KeyCode::Char(c) if !ctrl => {
            app.insert(c);
            app.menu_sel = 0;
            if c == '@' && app.files.is_none() {
                app.files = Some(project_files(&s.cwd));
            }
        }
        KeyCode::Backspace => {
            if app.cursor > 0 {
                app.cursor -= 1;
                app.input.remove(app.cursor);
                app.menu_sel = 0;
            }
        }
        KeyCode::Delete => {
            if app.cursor < app.input.len() {
                app.input.remove(app.cursor);
            }
        }
        KeyCode::Left => app.cursor = app.cursor.saturating_sub(1),
        KeyCode::Right => app.cursor = (app.cursor + 1).min(app.input.len()),
        KeyCode::Home => app.cursor = 0,
        KeyCode::End => app.cursor = app.input.len(),
        KeyCode::Up => {
            if app.input.contains(&'\n') || app.hist.is_empty() {
                return;
            }
            let pos = match app.hist_pos {
                None => app.hist.len() - 1,
                Some(p) => p.saturating_sub(1),
            };
            app.hist_pos = Some(pos);
            let t = app.hist[pos].clone();
            app.set_input(&t);
        }
        KeyCode::Down => {
            if let Some(p) = app.hist_pos {
                if p + 1 < app.hist.len() {
                    app.hist_pos = Some(p + 1);
                    let t = app.hist[p + 1].clone();
                    app.set_input(&t);
                } else {
                    app.hist_pos = None;
                    app.set_input("");
                }
            }
        }
        _ => {}
    }
}

fn project_files(cwd: &std::path::Path) -> Vec<String> {
    ignore::WalkBuilder::new(cwd)
        .build()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .take(5000)
        .map(|e| crate::tools::rel(cwd, e.path()))
        .collect()
}

// ---------- banner ----------
fn banner(s: &Shared) -> Vec<Line<'static>> {
    let (model, title, msgs, key_warning) = s.rt.block_on(async {
        let a = s.agent.lock().await;
        let p = a.cfg.resolve(None).ok();
        let model = p.as_ref().map(|p| format!("{} · {}", p.name, p.model)).unwrap_or_default();
        let warn = p
            .as_ref()
            .filter(|p| p.api_key.is_empty() && p.key_env.is_some())
            .map(|p| format!("No API key for {0}. Run /key {0} <key> or set {1}", p.name, p.key_env.clone().unwrap_or_default()));
        (model, a.title.clone(), a.history.len(), warn)
    });
    let w = crossterm_width().min(90) as usize;
    let border = st(ORANGE);
    let rows: Vec<Vec<Span<'static>>> = vec![
        vec![
            Span::styled("✻ ", st(ORANGE)),
            Span::styled(format!("Welcome to Rustard v{}", env!("CARGO_PKG_VERSION")), Style::default().add_modifier(Modifier::BOLD)),
        ],
        vec![],
        vec![Span::styled("  /help for help · /model to switch models · ? for shortcuts", st(SUBTLE))],
        vec![],
        vec![Span::styled(format!("  model: {model}"), st(SUBTLE))],
        vec![Span::styled(format!("  cwd:   {}", s.cwd.display()), st(SUBTLE))],
    ];
    let mut out = vec![Line::from(Span::styled(format!("╭{}╮", "─".repeat(w.saturating_sub(2))), border))];
    for r in rows {
        let lw: usize = r.iter().map(|s| s.content.width()).sum();
        let mut spans = vec![Span::styled("│ ", border)];
        spans.extend(r);
        spans.push(Span::raw(" ".repeat(w.saturating_sub(3).saturating_sub(lw))));
        spans.push(Span::styled("│", border));
        out.push(Line::from(spans));
    }
    out.push(Line::from(Span::styled(format!("╰{}╯", "─".repeat(w.saturating_sub(2))), border)));
    out.push(Line::from(""));
    if msgs > 0 {
        out.push(Line::from(Span::styled(format!("  ⎿  Resumed \"{title}\" ({msgs} messages) · /tree for branches"), st(SUBTLE))));
        out.push(Line::from(""));
    }
    if let Some(wn) = key_warning {
        out.push(Line::from(Span::styled(format!("  ⚠ {wn}"), st(Color::Yellow))));
        out.push(Line::from(""));
    }
    out
}

fn crossterm_width() -> u16 {
    ratatui::crossterm::terminal::size().map(|(w, _)| w).unwrap_or(80)
}

// ---------- main loop ----------
pub fn run(s: Shared) -> Result<()> {
    let show_thinking = s.rt.block_on(async { s.agent.lock().await.cfg.show_thinking });
    enable_raw_mode()?;
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        prev_hook(info);
    }));
    let res = (|| -> Result<()> {
        let mut screen = Screen { term: new_term(4)?, height: 4, area: Rect::default() };
        let mut app = App::new(crossterm_width(), show_thinking);
        let b = banner(&s);
        screen.area = Rect { x: 0, y: 0, width: crossterm_width(), height: 4 };
        screen.commit(b)?;
        screen.area = screen.term.draw(|_| {})?.area;
        main_loop(&mut screen, &mut app, &s)?;
        // leave the transcript, drop the live area
        let pending = std::mem::take(&mut app.commits);
        screen.commit(pending)?;
        screen.term.clear()?;
        Ok(())
    })();
    disable_raw_mode()?;
    println!();
    res
}

fn main_loop(screen: &mut Screen, app: &mut App, s: &Shared) -> Result<()> {
    let mut rx = s.bus.subscribe();
    let mut pending: VecDeque<CEvent> = VecDeque::new();
    loop {
        loop {
            match rx.try_recv() {
                Ok(ev) => app.on_event(ev),
                Err(TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        if !app.busy
            && app.stale
            && let Ok(a) = s.agent.try_lock()
        {
            refresh_status(app, &a);
            if let Some(next) = app.queue.pop_front() {
                drop(a);
                start_turn(app, s, next);
            }
        }
        app.width = crossterm_width();
        app.tick = app.tick.wrapping_add(1);

        // Resize the live area first (its position is known from the last draw), then commit
        // finished lines above it, then redraw (which refreshes the position).
        let (lines, cursor) = live_lines(app);
        let (_, rows) = ratatui::crossterm::terminal::size().unwrap_or((80, 24));
        let h = (lines.len() as u16).clamp(1, rows.saturating_sub(1).max(1));
        screen.set_height(h)?;
        let commits = std::mem::take(&mut app.commits);
        if !commits.is_empty() {
            screen.commit(commits)?;
        }
        let skip = lines.len().saturating_sub(h as usize);
        let frame = screen.term.draw(|f| {
            let area = f.area();
            f.render_widget(Paragraph::new(lines[skip..].to_vec()).block(Block::default().border_type(BorderType::Plain)), area);
            if let Some((x, y)) = cursor {
                let y = (y as usize).saturating_sub(skip) as u16;
                if y < area.height {
                    f.set_cursor_position(Position::new(area.x + x.min(area.width.saturating_sub(1)), area.y + y));
                }
            }
        })?;
        screen.area = frame.area;
        if app.quit {
            if let Some(c) = &app.cancel {
                c.cancel();
            }
            return Ok(());
        }

        let ev = match pending.pop_front() {
            Some(e) => Some(e),
            None if event::poll(Duration::from_millis(if app.busy { 33 } else { 120 }))? => Some(event::read()?),
            None => None,
        };
        let Some(ev) = ev else { continue };
        match ev {
            CEvent::Key(k) if k.kind == KeyEventKind::Press => {
                // A paste arrives as a burst of keys; an Enter followed immediately by more input
                // is part of the paste, so it becomes a newline instead of sending.
                let mut more = false;
                if k.code == KeyCode::Enter && pending.is_empty() {
                    while event::poll(Duration::ZERO)? {
                        let next = event::read()?;
                        if matches!(&next, CEvent::Key(n) if n.kind != KeyEventKind::Press) {
                            continue;
                        }
                        more = true;
                        pending.push_back(next);
                        break;
                    }
                }
                on_key(app, s, k, more);
            }
            CEvent::Paste(text) => {
                for c in text.replace("\r\n", "\n").chars() {
                    app.insert(c);
                }
            }
            CEvent::Resize(w, _) => app.width = w,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line]) -> String {
        lines.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>() + "\n").collect()
    }

    #[test]
    fn streams_text_tools_and_diffs() {
        let mut app = App::new(80, true);
        app.busy = true;
        app.on_event(Event::Thinking { delta: "plan the change\n".into() });
        app.on_event(Event::Text { delta: "I'll create **hello.py** with `print`.\n".into() });
        app.on_event(Event::ToolStart { id: "1".into(), name: "write_file".into() });
        app.on_event(Event::CodeStream {
            id: "1".into(),
            tool: "write".into(),
            path: "hello.py".into(),
            delta: "print('hi')\nprint('yo')".into(),
            old: None,
        });
        let (live, cursor) = live_lines(&app);
        let live_text = text(&live);
        assert!(live_text.contains("Write(hello.py)"), "{live_text}");
        assert!(live_text.contains("print('yo')▌"), "{live_text}");
        assert!(live_text.contains("esc to interrupt"), "{live_text}");
        assert!(live_text.contains("> "), "{live_text}");
        assert!(cursor.is_some());

        let hunks = crate::diff::Plan::new("", "print('hi')\nprint('yo')\n").views(2);
        app.on_event(Event::ToolCall {
            id: "1".into(),
            name: "write_file".into(),
            summary: "hello.py".into(),
            args: serde_json::json!({}),
        });
        app.on_event(Event::FileDiff { id: "1".into(), path: "hello.py".into(), added: 2, removed: 0, hunks });
        app.on_event(Event::ToolResult {
            id: "1".into(),
            name: "write_file".into(),
            ok: true,
            output: "Created hello.py (2 lines)".into(),
        });
        app.on_event(Event::Done);
        let committed = text(&app.commits);
        assert!(committed.contains("✻ plan the change"), "{committed}");
        assert!(committed.contains("⏺ I'll create hello.py with print."), "{committed}");
        assert!(committed.contains("⏺ Write(hello.py)"), "{committed}");
        assert!(committed.contains("Wrote 2 lines to hello.py"), "{committed}");
        assert!(committed.contains("     1 + print('hi')"), "{committed}");
        assert!(!app.busy);
    }

    #[test]
    fn approval_and_menus() {
        let mut app = App::new(80, true);
        app.set_input("/mo");
        let m = app.menu();
        assert!(m.iter().any(|(c, _)| c == "/model"));
        let old = "a\nb\nc\nd\ne\nf\ng\n";
        let hunks = crate::diff::Plan::new(old, "a\nB\nc\nd\ne\nf\nG\n").views(1);
        app.on_event(Event::ApprovalRequest {
            id: "x".into(),
            tool: "edit_file".into(),
            summary: "f.txt".into(),
            detail: String::new(),
            hunks,
        });
        let (live, _) = live_lines(&app);
        let t = text(&live);
        assert!(t.contains("Do you want to make this edit?"), "{t}");
        assert!(t.contains("Review each change (2 hunks)"), "{t}");
        assert!(t.contains("❯ 1. Yes"), "{t}");
    }
}
