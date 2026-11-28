mod fs;
pub mod graph;
mod search;
pub mod shell;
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
    pub shell: &'a shell::ShellManager,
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
            description: "Run a shell command (the shell is named in the system prompt). The working directory persists between calls, so `cd` works. \
stdin is closed: never run anything interactive (editors, pagers, REPLs, prompts). Pass flags like --yes or --no-input instead. \
Output streams to the user live, and you get the exit code plus output (long output keeps its start and end). \
For servers, watchers or anything long-running, set background=true and use shell_output, shell_input and shell_kill.",
            parameters: json!({"type":"object","properties":{
                "command":{"type":"string"},
                "timeout_sec":{"type":"integer","description":"Foreground timeout, default 120, max 1800"},
                "background":{"type":"boolean","description":"Start as a background job and return immediately with its id"},
                "workdir":{"type":"string","description":"Run in this directory instead of the current one (does not change it)"}},
                "required":["command"]}),
            needs_approval: true,
        },
        ToolDef {
            name: "shell_output",
            description: "Read new output from a background job since the last read, and see whether it's still running. Use wait_sec to wait for output, for example until a dev server prints its URL.",
            parameters: json!({"type":"object","properties":{
                "id":{"type":"integer"},
                "wait_sec":{"type":"integer","description":"Wait up to this long for new output or exit (max 120)"},
                "filter":{"type":"string","description":"Only return lines matching this regex"}},
                "required":["id"]}),
            needs_approval: false,
        },
        ToolDef {
            name: "shell_input",
            description: "Write text to a background job's stdin (a newline is appended unless newline=false). Use it to answer prompts from a program you started.",
            parameters: json!({"type":"object","properties":{
                "id":{"type":"integer"},
                "text":{"type":"string"},
                "newline":{"type":"boolean"}},
                "required":["id","text"]}),
            needs_approval: false,
        },
        ToolDef {
            name: "shell_kill",
            description: "Stop a background job and all of its child processes.",
            parameters: json!({"type":"object","properties":{"id":{"type":"integer"}},"required":["id"]}),
            needs_approval: false,
        },
        ToolDef {
            name: "shell_list",
            description: "Show the current working directory and all background jobs with their status.",
            parameters: json!({"type":"object","properties":{}}),
            needs_approval: false,
        },
        ToolDef {
            name: "todo_write",
            description: "Plan and track multi-step work as a checklist the user can see. Use it for any task with 3 or more steps. \
Send the complete list every time. Keep exactly one item in_progress, and mark items completed as soon as they're done. Don't batch updates.",
            parameters: json!({"type":"object","properties":{
                "todos":{"type":"array","items":{"type":"object","properties":{
                    "content":{"type":"string"},
                    "status":{"type":"string","enum":["pending","in_progress","completed"]}},
                    "required":["content","status"]}}},
                "required":["todos"]}),
            needs_approval: false,
        },
        ToolDef {
            name: "web_fetch",
            description: "Fetch a URL and return its text content (HTML is converted to plain text).",
            parameters: json!({"type":"object","properties":{"url":{"type":"string"}},"required":["url"]}),
            needs_approval: false,
        },
        ToolDef {
            name: "graphify",
            description: "Code knowledge graph of the project (files, symbols, imports). Use it to orient in a large or unfamiliar codebase before grepping around. action=build indexes the repo; report gives hubs, entry points, dependencies and a directory map; query finds files/symbols by name and shows what they import and what imports them.",
            parameters: json!({"type":"object","properties":{
                "action":{"type":"string","enum":["build","report","query"]},
                "query":{"type":"string","description":"Name or path fragment, for action=query"}},
                "required":["action"]}),
            needs_approval: false,
        },
        ToolDef {
            name: "use_skill",
            description: "Load the full instructions of a skill listed in the system prompt, then follow them.",
            parameters: json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}),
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
        "shell_output" => shell::output(args, ctx).await?,
        "shell_input" => shell::input(args, ctx).await?,
        "shell_kill" => shell::kill(args, ctx)?,
        "shell_list" => shell::list(ctx)?,
        "web_fetch" => web::fetch(args, ctx).await?,
        "graphify" => {
            let cwd = ctx.cwd.to_path_buf();
            let action = str_arg(args, "action")?.to_string();
            let q = args.get("query").and_then(Value::as_str).map(String::from);
            tokio::task::spawn_blocking(move || graph::run(&cwd, &action, q.as_deref())).await??
        }
        "use_skill" => crate::skills::load_text(ctx.cwd, str_arg(args, "name")?)?,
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
        "run_shell" => {
            let bg = if args.get("background").and_then(Value::as_bool).unwrap_or(false) { " &" } else { "" };
            format!("{}{bg}", one_line(&s("command"), 100))
        }
        "shell_output" | "shell_kill" | "shell_input" => {
            let id = args.get("id").and_then(Value::as_u64).map(|v| v.to_string()).unwrap_or_default();
            if name == "shell_input" { format!("{id}: {}", one_line(&s("text"), 60)) } else { id }
        }
        "shell_list" => String::new(),
        "todo_write" => {
            let n = args.get("todos").and_then(Value::as_array).map_or(0, |a| a.len());
            format!("{n} items")
        }
        "web_fetch" => s("url"),
        "graphify" => {
            let q = s("query");
            if q.is_empty() { s("action") } else { format!("{} {q}", s("action")) }
        }
        "use_skill" => s("name"),
        _ => one_line(&args.to_string(), 100),
    }
}

/// Proposed file change for write/edit calls: (path, before, after).
pub fn propose(cwd: &Path, name: &str, args: &Value) -> Result<(PathBuf, Option<String>, String)> {
    fs::propose(cwd, name, args)
}

/// Claude-Code-style display name for a tool, e.g. `Write`, `Update`, `Bash`.
pub fn display_name(name: &str) -> &str {
    match name {
        "read_file" => "Read",
        "write_file" => "Write",
        "edit_file" => "Update",
        "list_dir" => "List",
        "glob" => "Glob",
        "grep" => "Search",
        "run_shell" => {
            if cfg!(windows) {
                "PowerShell"
            } else {
                "Bash"
            }
        }
        "web_fetch" => "Fetch",
        "shell_output" => "ShellOutput",
        "shell_input" => "ShellInput",
        "shell_kill" => "KillShell",
        "shell_list" => "Shells",
        "todo_write" => "Update Todos",
        "graphify" => "Graph",
        "use_skill" => "Skill",
        other => other,
    }
}

/// What the user sees when asked to approve a call: (summary, detail, hunks).
pub fn approval_text(name: &str, args: &Value, cwd: &Path) -> (String, String, Vec<crate::diff::Hunk>) {
    let summary = summarize(name, args);
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("");
    match name {
        "run_shell" => {
            let mut d = format!("$ {}", s("command"));
            if let Some(w) = args.get("workdir").and_then(Value::as_str) {
                d.push_str(&format!("\n(in {w})"));
            }
            if args.get("background").and_then(Value::as_bool).unwrap_or(false) {
                d.push_str("\n(runs in the background)");
            }
            if let Some(why) = shell::danger(s("command")) {
                d = format!("⚠ Potentially destructive: {why}\n{d}");
            }
            (summary, d, vec![])
        }
        "write_file" | "edit_file" => match propose(cwd, name, args) {
            Ok((_, before, after)) => {
                let plan = crate::diff::Plan::new(before.as_deref().unwrap_or(""), &after);
                let hunks = plan.views(2);
                let head = match &before {
                    Some(b) => format!("{} lines → {} lines", b.lines().count(), after.lines().count()),
                    None => format!("new file, {} lines", after.lines().count()),
                };
                (summary, format!("{head}\n{}", crate::diff::render(&hunks, 60)), hunks)
            }
            Err(e) => (summary, format!("(this change will fail: {e})"), vec![]),
        },
        _ => (summary, String::new(), vec![]),
    }
}
