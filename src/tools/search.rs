use super::{rel, resolve, str_arg};
use anyhow::{Context, Result};
use globset::{Glob, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_FILES_SCANNED: usize = 50_000;

fn walker(base: &Path) -> ignore::Walk {
    WalkBuilder::new(base)
        .hidden(false)
        .filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            !matches!(n.as_ref(), ".git" | "node_modules" | "target" | ".venv" | "__pycache__")
        })
        .build()
}

fn matcher(pattern: &str) -> Result<GlobMatcher> {
    // A bare pattern like "*.rs" matches at any depth.
    let p = if pattern.contains('/') { pattern.to_string() } else { format!("**/{pattern}") };
    Ok(Glob::new(&p).with_context(|| format!("bad glob \"{pattern}\""))?.compile_matcher())
}

fn files(base: &Path) -> impl Iterator<Item = PathBuf> {
    walker(base)
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .take(MAX_FILES_SCANNED)
        .map(|e| e.into_path())
}

pub fn glob(cwd: &Path, args: &Value) -> Result<String> {
    let base = resolve(cwd, args.get("path").and_then(Value::as_str).unwrap_or("."));
    let m = matcher(str_arg(args, "pattern")?)?;
    let mut hits: Vec<String> = files(&base).filter(|p| m.is_match(rel(&base, p))).map(|p| rel(cwd, &p)).collect();
    hits.sort();
    let n = hits.len();
    if n == 0 {
        return Ok("No files matched.".into());
    }
    hits.truncate(500);
    let mut out = hits.join("\n");
    if n > 500 {
        out.push_str(&format!("\n… {} more", n - 500));
    }
    Ok(out)
}

pub fn grep(cwd: &Path, args: &Value) -> Result<String> {
    let re = RegexBuilder::new(str_arg(args, "pattern")?)
        .case_insensitive(args.get("ignore_case").and_then(Value::as_bool).unwrap_or(false))
        .build()?;
    let base = resolve(cwd, args.get("path").and_then(Value::as_str).unwrap_or("."));
    let filter = args.get("glob").and_then(Value::as_str).map(matcher).transpose()?;
    let targets: Vec<PathBuf> = if base.is_file() { vec![base.clone()] } else { files(&base).collect() };
    let max = 200;
    let mut out = vec![];
    let mut total = 0usize;
    for path in targets {
        if let Some(f) = &filter
            && !f.is_match(rel(&base, &path))
            && !f.is_match(path.file_name().unwrap_or_default())
        {
            continue;
        }
        let Ok(md) = path.metadata() else { continue };
        if md.len() > 2_000_000 {
            continue;
        }
        let mut buf = Vec::new();
        if std::fs::File::open(&path).and_then(|mut f| f.read_to_end(&mut buf)).is_err() {
            continue;
        }
        if buf.iter().take(8000).any(|&b| b == 0) {
            continue; // binary
        }
        let text = String::from_utf8_lossy(&buf);
        for (i, line) in text.lines().enumerate() {
            if re.is_match(line) {
                total += 1;
                if out.len() < max {
                    let line = line.trim();
                    let line: String = line.chars().take(300).collect();
                    out.push(format!("{}:{}: {line}", rel(cwd, &path), i + 1));
                }
            }
        }
    }
    if out.is_empty() {
        return Ok("No matches.".into());
    }
    let mut s = out.join("\n");
    if total > max {
        s.push_str(&format!("\n… {} more matches", total - max));
    }
    Ok(s)
}
