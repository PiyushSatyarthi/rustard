use super::{rel, resolve, str_arg};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::path::Path;

pub fn read_file(cwd: &Path, args: &Value) -> Result<String> {
    let path = resolve(cwd, str_arg(args, "path")?);
    if path.is_dir() {
        bail!("{} is a directory; use list_dir", rel(cwd, &path));
    }
    let bytes = std::fs::read(&path).with_context(|| format!("cannot read {}", rel(cwd, &path)))?;
    let text = String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("{} is binary or not UTF-8", rel(cwd, &path)))?;
    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(2000).max(1) as usize;
    let total = text.lines().count();
    if total == 0 {
        return Ok("(empty file)".into());
    }
    let mut out = String::new();
    for (i, line) in text.lines().enumerate().skip(offset - 1).take(limit) {
        let line = if line.len() > 2000 { &line[..line.char_indices().nth(2000).map_or(line.len(), |(i, _)| i)] } else { line };
        out.push_str(&format!("{:>5}\t{line}\n", i + 1));
    }
    let shown_end = (offset - 1 + limit).min(total);
    if shown_end < total || offset > 1 {
        out.push_str(&format!("(lines {offset}-{shown_end} of {total})\n"));
    }
    Ok(out)
}

pub fn write_file(cwd: &Path, args: &Value) -> Result<String> {
    let path = resolve(cwd, str_arg(args, "path")?);
    let content = str_arg(args, "content")?;
    let existed = path.exists();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, content).with_context(|| format!("cannot write {}", rel(cwd, &path)))?;
    Ok(format!("{} {} ({} lines)", if existed { "Overwrote" } else { "Created" }, rel(cwd, &path), content.lines().count()))
}

/// Computes the edited content without writing it. Returns (path, before, after, replacements).
fn plan_edit(cwd: &Path, args: &Value) -> Result<(std::path::PathBuf, String, String, usize)> {
    let path = resolve(cwd, str_arg(args, "path")?);
    let old = str_arg(args, "old_string")?;
    let new = str_arg(args, "new_string")?;
    let all = args.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
    if old.is_empty() {
        bail!("old_string is empty; use write_file to create a file");
    }
    let text = std::fs::read_to_string(&path).with_context(|| format!("cannot read {}", rel(cwd, &path)))?;
    let count = text.matches(old).count();
    if count == 0 {
        bail!("old_string not found in {}. Read the file and copy the text exactly.", rel(cwd, &path));
    }
    if count > 1 && !all {
        bail!("old_string occurs {count} times in {}; add more context or set replace_all", rel(cwd, &path));
    }
    let updated = if all { text.replace(old, new) } else { text.replacen(old, new, 1) };
    Ok((path, text, updated, count))
}

pub fn edit_file(cwd: &Path, args: &Value) -> Result<String> {
    let (path, _, updated, count) = plan_edit(cwd, args)?;
    std::fs::write(&path, &updated)?;
    Ok(format!("Edited {} ({} replacement{})", rel(cwd, &path), count, if count == 1 { "" } else { "s" }))
}

/// What a write/edit call would do: (path, current content if any, proposed content).
pub fn propose(cwd: &Path, name: &str, args: &Value) -> Result<(std::path::PathBuf, Option<String>, String)> {
    match name {
        "write_file" => {
            let path = resolve(cwd, str_arg(args, "path")?);
            let before = std::fs::read_to_string(&path).ok();
            Ok((path, before, str_arg(args, "content")?.to_string()))
        }
        "edit_file" => {
            let (path, before, after, _) = plan_edit(cwd, args)?;
            Ok((path, Some(before), after))
        }
        _ => bail!("{name} does not change files"),
    }
}

pub fn list_dir(cwd: &Path, args: &Value) -> Result<String> {
    let p = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let path = resolve(cwd, p);
    let mut entries: Vec<(bool, String, u64)> = std::fs::read_dir(&path)
        .with_context(|| format!("cannot list {}", rel(cwd, &path)))?
        .filter_map(|e| e.ok())
        .map(|e| {
            let md = e.metadata().ok();
            (md.as_ref().is_some_and(|m| m.is_dir()), e.file_name().to_string_lossy().into_owned(), md.map_or(0, |m| m.len()))
        })
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.to_lowercase().cmp(&b.1.to_lowercase())));
    if entries.is_empty() {
        return Ok("(empty directory)".into());
    }
    let max = 500;
    let mut out: Vec<String> =
        entries.iter().take(max).map(|(dir, name, size)| if *dir { format!("{name}/") } else { format!("{name}  ({size} B)") }).collect();
    if entries.len() > max {
        out.push(format!("… {} more", entries.len() - max));
    }
    Ok(out.join("\n"))
}
