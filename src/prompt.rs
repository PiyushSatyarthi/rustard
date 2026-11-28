use crate::config::Provider;
use std::path::Path;

const PROJECT_FILES: [&str; 3] = ["RUSTARD.md", "AGENTS.md", "CLAUDE.md"];

pub fn system(cwd: &Path, p: &Provider, pinned: &[std::path::PathBuf], active_skills: &[String]) -> String {
    let shell = if cfg!(windows) { "PowerShell" } else { "bash" };
    let mut s = format!(
        "You are Rustard, an autonomous AI coding agent running in the user's terminal on their own machine. \
You help with software engineering: reading, writing and editing code, running commands, debugging and explaining.

# Environment
- Working directory: {cwd}
- OS: {os}; run_shell uses {shell}
- Date: {date}
- Model: {prov}/{model}

# How to work
- Explore before changing things: use glob, grep, list_dir and read_file to find the relevant code. Don't guess at file contents.
- Always read a file before editing it. Prefer edit_file for targeted changes; use write_file for new files or full rewrites.
- After making changes, verify them with run_shell (build, tests, lint) when that makes sense.
- Write and edit tools and shell commands may require the user's approval; if denied, don't retry the same thing. Ask or adapt.
- Between steps, tell the user briefly what you're doing. Keep the final answer short and concrete.
- Never invent tool output. If something fails, say so plainly.
- Paths can be relative to the working directory.
",
        cwd = cwd.display(),
        os = std::env::consts::OS,
        date = today(),
        prov = p.name,
        model = p.model,
    );
    for f in PROJECT_FILES {
        if let Ok(text) = std::fs::read_to_string(cwd.join(f)) {
            let text: String = text.chars().take(20_000).collect();
            s.push_str(&format!("\n# Project instructions ({f})\n{text}\n"));
            break;
        }
    }
    let skills = crate::skills::list(cwd);
    if !skills.is_empty() {
        s.push_str("\n# Skills\nSpecialised instructions you can load with the use_skill tool when a task matches:\n");
        for sk in &skills {
            s.push_str(&format!("- {}: {}\n", sk.name, sk.description));
        }
    }
    for name in active_skills {
        if let Some(sk) = skills.iter().find(|k| &k.name == name) {
            s.push_str(&format!("\n# Active skill: {} (always follow these instructions)\n{}\n", sk.name, sk.body));
        }
    }
    if !pinned.is_empty() {
        s.push_str("\n# Pinned context files (current content, kept up to date by the user's tool)\n");
        let mut budget = 120_000usize;
        for path in pinned {
            let rel = crate::tools::rel(cwd, path);
            match std::fs::read_to_string(path) {
                Ok(text) if text.len() <= budget => {
                    budget -= text.len();
                    s.push_str(&format!("<file path=\"{rel}\">\n{text}\n</file>\n"));
                }
                Ok(_) => s.push_str(&format!("<file path=\"{rel}\">(too large to include; read it with read_file)</file>\n")),
                Err(_) => s.push_str(&format!("<file path=\"{rel}\">(unreadable)</file>\n")),
            }
        }
    }
    s
}

fn today() -> String {
    // Civil date from the Unix epoch without pulling in a date crate.
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}
