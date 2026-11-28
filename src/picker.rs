//! Inline arrow-key picker (like Claude Code's /model menu): renders below the prompt,
//! filters as you type, and erases itself when done.

use crossterm::cursor::{MoveToColumn, MoveUp};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::style::Print;
use crossterm::terminal::{self, Clear, ClearType};
use crossterm::{queue, terminal::disable_raw_mode};
use std::io::{Write, stdout};

pub struct Item {
    pub label: String,
    pub hint: String,
}

const ROWS: usize = 12;

fn paint(code: &str, s: &str) -> String {
    if std::env::var_os("NO_COLOR").is_some() { s.to_string() } else { format!("\x1b[{code}m{s}\x1b[0m") }
}

/// Returns the index of the chosen item, or None if cancelled.
pub fn pick(title: &str, items: &[Item], initial: usize) -> std::io::Result<Option<usize>> {
    let mut out = stdout();
    terminal::enable_raw_mode()?;
    let mut filter = String::new();
    let mut sel = initial.min(items.len().saturating_sub(1));
    let mut drawn: u16 = 0;
    let result = loop {
        let f = filter.to_lowercase();
        let matches: Vec<usize> = (0..items.len())
            .filter(|&i| f.is_empty() || items[i].label.to_lowercase().contains(&f) || items[i].hint.to_lowercase().contains(&f))
            .collect();
        sel = sel.min(matches.len().saturating_sub(1));
        let start = if sel >= ROWS { sel + 1 - ROWS } else { 0 };

        if drawn > 0 {
            queue!(out, MoveUp(drawn))?;
        }
        queue!(out, MoveToColumn(0), Clear(ClearType::FromCursorDown))?;
        let mut lines: u16 = 0;
        let filter_hint = if filter.is_empty() {
            "type to filter · ↑↓ move · Enter select · Esc cancel".to_string()
        } else {
            format!("filter: {filter}")
        };
        queue!(out, Print(format!(" {}  {}\r\n", paint("1", title), paint("90", &filter_hint))))?;
        lines += 1;
        for (row, &i) in matches.iter().enumerate().skip(start).take(ROWS) {
            let it = &items[i];
            let line = if row == sel {
                format!(" {} {}  {}\r\n", paint("38;5;208", "❯"), paint("1;38;5;208", &it.label), paint("90", &it.hint))
            } else {
                format!("   {}  {}\r\n", it.label, paint("90", &it.hint))
            };
            queue!(out, Print(line))?;
            lines += 1;
        }
        if matches.is_empty() {
            queue!(out, Print(format!("   {}\r\n", paint("90", "(no matches)"))))?;
            lines += 1;
        } else if matches.len() > ROWS {
            queue!(out, Print(format!("   {}\r\n", paint("90", &format!("{} of {} shown", ROWS.min(matches.len()), matches.len())))))?;
            lines += 1;
        }
        out.flush()?;
        drawn = lines;

        if let Event::Key(k) = event::read()? {
            if k.kind != KeyEventKind::Press {
                continue;
            }
            match k.code {
                KeyCode::Up => sel = sel.saturating_sub(1),
                KeyCode::Down => {
                    if sel + 1 < matches.len() {
                        sel += 1
                    }
                }
                KeyCode::PageUp => sel = sel.saturating_sub(ROWS),
                KeyCode::PageDown => sel = (sel + ROWS).min(matches.len().saturating_sub(1)),
                KeyCode::Enter => break matches.get(sel).copied(),
                KeyCode::Esc => break None,
                KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => break None,
                KeyCode::Backspace => {
                    filter.pop();
                    sel = 0;
                }
                KeyCode::Char(c) => {
                    filter.push(c);
                    sel = 0;
                }
                _ => {}
            }
        }
    };
    queue!(out, MoveUp(drawn), MoveToColumn(0), Clear(ClearType::FromCursorDown))?;
    out.flush()?;
    disable_raw_mode()?;
    Ok(result)
}
