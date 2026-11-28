mod fs;
mod search;
mod shell;
mod web;

use crate::events::Bus;
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

pub struct ToolDef {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters: Value,
    /// Writes and shell commands need the user's OK unless auto-approve is on.
    pub needs_approval: bool,
}

pub struct Ctx<'a> {
    pub cwd: &'a Path,
    pub bus: &'a Bus,
    pub call_id: &'a str,
    pub cancel: &'a CancellationToken,
    pub client: &'a reqwest::Client,
}

pub const MAX_OUTPUT: usize = 30_000;

pub fn defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "read_file",
            description: "Read a UTF-8 text file. Returns numbered lines. Use offset/limit for large files.",
            parameters: json!({"type":"object","properties":{
                "path":{"type":"string","description":"File path, absolute or relative to the working directory"},
                "offset":{"type":"integer","description":"1-based line to start from"},
                "limit":{"type":"integer","description":"Max lines to return (default 2000)"}},
                "required":["path"]}),
            needs_approval: false,
        },
        ToolDef {
            name: "write_file",
            description: "Create a new file or completely overwrite an existing one with the given content. Parent directories are created.",
            parameters: json!({"type":"object","properties":{
                "path":{"type":"string"},
                "content":{"type":"string","description":"The full file content"}},
                "required":["path","content"]}),
            needs_approval: true,
        },
        ToolDef {
            name: "edit_file",
            description: "Replace an exact snippet in a file. old_string must match the file exactly (including whitespace) and be unique unless replace_all is true. Read the file first.",
            parameters: json!({"type":"object","properties":{
                "path":{"type":"string"},
                "old_string":{"type":"string"},
                "new_string":{"type":"string"},
                "replace_all":{"type":"boolean"}},
                "required":["path","old_string","new_string"]}),
            needs_approval: true,
        },
        ToolDef {
            name: "list_dir",
            description: "List a directory's entries (directories end with /).",
            parameters: json!({"type":"object","properties":{"path":{"type":"string","description":"Defaults to the working directory"}}}),
            needs_approval: false,
        },
        ToolDef {
            name: "glob",
            description: "Find files by glob pattern, e.g. \"**/*.rs\" or \"src/**/test_*.py\". Respects .gitignore.",
            parameters: json!({"type":"object","properties":{
                "pattern":{"type":"string"},
                "path":{"type":"string","description":"Directory to search (default: working directory)"}},
                "required":["pattern"]}),
            needs_approval: false,
        },
        ToolDef {
            name: "grep",
            description: "Search file contents with a regular expression. Returns path:line: text. Respects .gitignore.",
            parameters: json!({"type":"object","properties":{
                "pattern":{"type":"string","description":"Regex (Rust syntax)"},
                "path":{"type":"string","description":"File or directory (default: working directory)"},
                "glob":{"type":"string","description":"Only search files matching this glob, e.g. \"*.ts\""},
                "ignore_case":{"type":"boolean"}},
                "required":["pattern"]}),
            needs_approval: false,
        },
        ToolDef {
            name: "run_shell",
            description: if cfg!(windows) {
                "Run a PowerShell command in the working directory (builds, tests, git, etc). Output streams live to the user. Non-interactive only."
            } else {
                "Run a bash command in the working directory (builds, tests, git, etc). Output streams live to the user. Non-interactive only."
            },
            parameters: json!({"type":"object","properties":{
                "command":{"type":"string"},
                "timeout_sec":{"type":"integer","description":"Default 120, max 600"}},
                "required":["command"]}),
            needs_approval: true,
        },
        ToolDef {
            name: "web_fetch",
            description: "Fetch a URL and return its text content (HTML is converted to plain text).",
            parameters: json!({"type":"object","properties":{"url":{"type":"string"}},"required":["url"]}),
            needs_approval: false,
        },
    ]
}

pub async fn run(name: &str, args: &Value, ctx: &Ctx<'_>) -> Result<String> {
    let out = match name {
        "read_file" => fs::read_file(ctx.cwd, args)?,
        "write_file" => fs::write_file(ctx.cwd, args)?,
        "edit_file" => fs::edit_file(ctx.cwd, args)?,
        "list_dir" => fs::list_dir(ctx.cwd, args)?,
        "glob" => search::glob(ctx.cwd, args)?,
        "grep" => search::grep(ctx.cwd, args)?,
        "run_shell" => shell::run(args, ctx).await?,
        "web_fetch" => web::fetch(args, ctx).await?,
        _ => bail!("unknown tool \"{name}\""),
    };
    Ok(truncate(&out, MAX_OUTPUT))
}

pub fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    match args.get(key).and_then(Value::as_str) {
        Some(s) => Ok(s),
        None => bail!("missing required string argument \"{key}\""),
    }
}

pub fn resolve(cwd: &Path, p: &str) -> PathBuf {
    let p = Path::new(p);
    if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
}

pub fn rel(cwd: &Path, p: &Path) -> String {
    p.strip_prefix(cwd).unwrap_or(p).to_string_lossy().replace('\\', "/")
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n…[truncated {} bytes]", &s[..cut], s.len() - cut)
}

fn one_line(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > max { format!("{}…", s.chars().take(max).collect::<String>()) } else { s }
}

/// Short human summary of a call, e.g. `src/main.rs` or `cargo test`.
pub fn summarize(name: &str, args: &Value) -> String {
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    match name {
        "read_file" | "write_file" | "edit_file" => s("path"),
        "list_dir" => {
            let p = s("path");
            if p.is_empty() { ".".into() } else { p }
        }
        "glob" => s("pattern"),
        "grep" => {
            let p = s("path");
            if p.is_empty() { s("pattern") } else { format!("{} in {p}", s("pattern")) }
        }
        "run_shell" => one_line(&s("command"), 100),
        "web_fetch" => s("url"),
        _ => one_line(&args.to_string(), 100),
    }
}

/// What the user sees when asked to approve a call: (summary, detail).
pub fn approval_text(name: &str, args: &Value, cwd: &Path) -> (String, String) {
    let summary = summarize(name, args);
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("");
    let cap = |text: &str, prefix: &str, n: usize| {
        let lines: Vec<&str> = text.lines().collect();
        let mut out: Vec<String> = lines.iter().take(n).map(|l| format!("{prefix}{l}")).collect();
        if lines.len() > n {
            out.push(format!("{prefix}… ({} more lines)", lines.len() - n));
        }
        out.join("\n")
    };
    let detail = match name {
        "run_shell" => format!("$ {}", s("command")),
        "write_file" => {
            let path = resolve(cwd, s("path"));
            let new_lines = s("content").lines().count();
            let head = match std::fs::read_to_string(&path) {
                Ok(old) => format!("overwrite ({} → {new_lines} lines)", old.lines().count()),
                Err(_) => format!("new file ({new_lines} lines)"),
            };
            format!("{head}\n{}", cap(s("content"), "+ ", 25))
        }
        "edit_file" => format!("{}\n{}", cap(s("old_string"), "- ", 20), cap(s("new_string"), "+ ", 30)),
        _ => String::new(),
    };
    (summary, detail)
}
