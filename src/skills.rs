//! Skills: folders containing a `SKILL.md` (YAML-ish frontmatter with `name` and
//! `description`, then Markdown instructions). Compatible with Claude Code skills.
//!
//! Lookup order: `<project>/.rustard/skills`, `~/.rustard/skills`, `~/.claude/skills`, then the
//! skills bundled into the binary. The model sees a short index and loads a skill's full text
//! on demand with the `use_skill` tool; `/skill <name>` pins one into every request.

use crate::config::home;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub body: String,
    pub dir: Option<PathBuf>,
    pub source: &'static str,
}

const BUNDLED: [(&str, &str); 5] = [
    (
        "ponytail-lite",
        "---\nname: ponytail-lite\ndescription: Minimal-code mode. Find the smallest correct change; avoid over-engineering.\n---\n\
Work like a lazy senior engineer: the best code is the code you don't write.\n\n\
1. Understand the actual problem first. Restate it in one sentence before changing anything.\n\
2. Look for an existing function, flag, config option or library feature that already solves it.\n\
3. Prefer the smallest diff that is correct. Change one place, not five.\n\
4. No speculative abstractions, no new layers, no \"for future use\" parameters, no unrequested refactors.\n\
5. Don't add dependencies for something a few lines can do.\n\
6. Delete code when you can. Fewer lines, fewer files, fewer moving parts.\n\
7. Stop when it works and is tested. Don't polish what wasn't asked for.\n\
8. If the request itself seems over-engineered, say so and propose the simpler option.\n",
    ),
    (
        "code-review",
        "---\nname: code-review\ndescription: Review changes for bugs, risky edge cases and unclear code, with concrete fixes.\n---\n\
Review the code the user points to (or the current uncommitted changes via `git diff`).\n\n\
- Focus on correctness first: logic errors, off-by-one, null/None handling, error paths, concurrency, resource leaks, security (injection, secrets, path traversal).\n\
- Then maintainability: naming, duplication, dead code, missing tests for risky logic.\n\
- For each finding give: file:line, what's wrong, a concrete failure scenario, and the fix.\n\
- Rank findings by severity. Skip nitpicks unless asked. If it looks good, say so briefly.\n",
    ),
    (
        "commit",
        "---\nname: commit\ndescription: Stage and commit current changes with a clear, conventional commit message.\n---\n\
1. Run `git status` and `git diff` (and `git diff --staged`) to see what changed.\n\
2. Group unrelated changes; ask before committing files that look accidental (build output, secrets, .env).\n\
3. Write the message: a short imperative subject (<= 72 chars, e.g. \"Fix crash when config is missing\"), a blank line, then why the change was made if it's not obvious.\n\
4. Commit with `git commit -m`. Never push unless the user asks.\n",
    ),
    (
        "test-writer",
        "---\nname: test-writer\ndescription: Write focused tests for existing code using the project's test framework.\n---\n\
1. Find the project's existing test setup (framework, folder layout, naming) and follow it exactly.\n\
2. Read the code under test. List the behaviours worth testing: normal cases, edge cases, error cases.\n\
3. Write small, independent tests with clear names. Avoid mocking what you can construct.\n\
4. Run the tests. If one fails, decide whether the test or the code is wrong and say which.\n",
    ),
    (
        "explain",
        "---\nname: explain\ndescription: Explain how a piece of code or a whole codebase works, at the level the user needs.\n---\n\
1. Locate the relevant code (use graphify for a big unfamiliar repo: build, then report/query).\n\
2. Start with a 2-3 sentence overview, then walk through the flow in order, citing file:line.\n\
3. Explain the why behind non-obvious decisions. Use a small diagram (ASCII) when it helps.\n\
4. End with where to look next if they want to change it.\n",
    ),
];

/// Curated store catalog: (name, description, git repo, optional sub-path).
pub const REGISTRY: [(&str, &str, &str, Option<&str>); 6] = [
    (
        "graphify",
        "Turn any folder (code, docs, PDFs, media) into a queryable knowledge graph",
        "https://github.com/safishamsi/graphify",
        None,
    ),
    (
        "ponytail",
        "The 'lazy senior developer' ruleset: smallest correct solution, less code",
        "https://github.com/DietrichGebert/ponytail",
        None,
    ),
    ("skill-creator", "Anthropic: create and iterate on new skills", "https://github.com/anthropics/skills", None),
    ("frontend-design", "Anthropic: distinctive, production-grade frontend UI", "https://github.com/anthropics/skills", None),
    ("webapp-testing", "Anthropic: test web apps with Playwright", "https://github.com/anthropics/skills", None),
    ("mcp-builder", "Anthropic: build high-quality MCP servers", "https://github.com/anthropics/skills", None),
];

pub fn parse(raw: &str) -> (Option<String>, Option<String>, String) {
    let raw = raw.trim_start_matches('\u{feff}');
    let Some(rest) = raw.strip_prefix("---") else { return (None, None, raw.to_string()) };
    let Some(end) = rest.find("\n---") else { return (None, None, raw.to_string()) };
    let front = &rest[..end];
    let body = rest[end + 4..].trim_start_matches(['\r', '\n']).to_string();
    let (mut name, mut desc) = (None, None);
    let mut last: Option<&str> = None;
    for line in front.lines() {
        if let Some((k, v)) = line.split_once(':').filter(|(k, _)| !k.starts_with(' ') && !k.is_empty()) {
            let v = v.trim().trim_matches(['"', '\'']).to_string();
            match k.trim() {
                "name" => name = Some(v),
                "description" => desc = Some(v.trim_start_matches(['>', '|']).trim().to_string()),
                _ => {}
            }
            last = Some(k.trim());
        } else if last == Some("description") && line.starts_with(' ') {
            // folded multi-line description
            let d = desc.get_or_insert_with(String::new);
            if !d.is_empty() {
                d.push(' ');
            }
            d.push_str(line.trim());
        }
    }
    (name, desc, body)
}

fn dirs(cwd: &Path) -> Vec<(PathBuf, &'static str)> {
    let mut v = vec![(cwd.join(".rustard").join("skills"), "project"), (home().join("skills"), "user")];
    if let Some(h) = dirs::home_dir() {
        v.push((h.join(".claude").join("skills"), "claude"));
    }
    v
}

pub fn list(cwd: &Path) -> Vec<Skill> {
    let mut out: Vec<Skill> = vec![];
    for (dir, source) in dirs(cwd) {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.join("SKILL.md").is_file()).collect();
        entries.sort();
        for d in entries {
            let Ok(raw) = std::fs::read_to_string(d.join("SKILL.md")) else { continue };
            let (name, desc, body) = parse(&raw);
            let name = name.unwrap_or_else(|| d.file_name().unwrap_or_default().to_string_lossy().into_owned());
            if out.iter().any(|s| s.name == name) {
                continue;
            }
            out.push(Skill { name, description: desc.unwrap_or_default(), body, dir: Some(d), source });
        }
    }
    for (name, raw) in BUNDLED {
        if !out.iter().any(|s| s.name == name) {
            let (_, desc, body) = parse(raw);
            out.push(Skill { name: name.into(), description: desc.unwrap_or_default(), body, dir: None, source: "bundled" });
        }
    }
    out
}

pub fn get(cwd: &Path, name: &str) -> Option<Skill> {
    list(cwd).into_iter().find(|s| s.name.eq_ignore_ascii_case(name))
}

/// Text returned by the `use_skill` tool.
pub fn load_text(cwd: &Path, name: &str) -> Result<String> {
    let Some(s) = get(cwd, name) else {
        let names: Vec<String> = list(cwd).into_iter().map(|s| s.name).collect();
        bail!("no skill named \"{name}\". Available: {}", names.join(", "));
    };
    let mut out = format!("# Skill: {}\n\n{}", s.name, s.body);
    if let Some(dir) = &s.dir {
        let extra: Vec<String> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != "SKILL.md")
            .collect();
        if !extra.is_empty() {
            out.push_str(&format!(
                "\n\n(Skill folder: {} — other files: {}. Read them with read_file if the instructions refer to them.)",
                dir.display(),
                extra.join(", ")
            ));
        }
    }
    Ok(out)
}

// ---------- install / remove ----------

fn find_skill_files(root: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 6 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(root) else { return };
    for e in rd.filter_map(|e| e.ok()) {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if p.is_dir() {
            if name != ".git" && name != "node_modules" {
                find_skill_files(&p, out, depth + 1);
            }
        } else if name == "SKILL.md" {
            out.push(p);
        }
    }
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let name = e.file_name();
        if name == ".git" {
            continue;
        }
        let (src, dst) = (e.path(), to.join(&name));
        if src.is_dir() { copy_dir(&src, &dst)? } else { std::fs::copy(&src, &dst).map(|_| ())? }
    }
    Ok(())
}

/// Removes a directory even when git has marked files read-only (Windows).
fn force_remove(dir: &Path) {
    fn unlock(p: &Path) {
        if let Ok(rd) = std::fs::read_dir(p) {
            for e in rd.flatten() {
                let path = e.path();
                if path.is_dir() {
                    unlock(&path);
                } else if let Ok(md) = path.metadata() {
                    let mut perm = md.permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    perm.set_readonly(false);
                    let _ = std::fs::set_permissions(&path, perm);
                }
            }
        }
    }
    unlock(dir);
    let _ = std::fs::remove_dir_all(dir);
}

/// Installs from a registry name, `owner/repo`, a git URL, or a GitHub `…/tree/<branch>/<path>` URL.
/// Returns the names installed.
pub fn install(spec: &str) -> Result<Vec<String>> {
    let entry = REGISTRY.iter().find(|e| e.0.eq_ignore_ascii_case(spec));
    let (mut repo, mut sub, want) = match entry {
        Some((name, _, repo, sub)) => (repo.to_string(), sub.map(String::from), Some(name.to_string())),
        None if spec.starts_with("http") || spec.starts_with("git@") => (spec.to_string(), None, None),
        None if spec.split('/').count() == 2 && !spec.contains(' ') => (format!("https://github.com/{spec}"), None, None),
        None => bail!("unknown skill \"{spec}\". Use a store name (/skills store), owner/repo, or a git URL"),
    };
    let mut branch = None;
    if let Some(i) = repo.find("/tree/") {
        let (base, rest) = repo.split_at(i);
        let mut parts = rest["/tree/".len()..].splitn(2, '/');
        branch = parts.next().map(String::from);
        sub = parts.next().map(String::from);
        repo = base.to_string();
    }
    let tmp = std::env::temp_dir().join(format!("rustard-skill-{}", crate::session::new_id()));
    let mut cmd = Command::new("git");
    cmd.args(["clone", "--depth", "1", "--quiet"]);
    if let Some(b) = &branch {
        cmd.args(["--branch", b]);
    }
    let out = cmd.arg(&repo).arg(&tmp).output().context("failed to run git (is it installed?)")?;
    if !out.status.success() {
        force_remove(&tmp);
        bail!("git clone failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let result = (|| -> Result<Vec<String>> {
        let root = match &sub {
            Some(s) => tmp.join(s),
            None => tmp.clone(),
        };
        let mut found = vec![];
        find_skill_files(&root, &mut found, 0);
        let dest_root = home().join("skills");
        std::fs::create_dir_all(&dest_root)?;
        let repo_name = repo.trim_end_matches(".git").rsplit('/').next().unwrap_or("skill").to_string();

        if found.is_empty() {
            // No SKILL.md: wrap the repo's rules file as a skill.
            let rules = ["AGENTS.md", "CLAUDE.md", ".cursorrules", "RULES.md", "README.md"]
                .iter()
                .map(|f| root.join(f))
                .find(|p| p.is_file())
                .ok_or_else(|| anyhow::anyhow!("no SKILL.md or rules file found in {repo}"))?;
            let name = want.clone().unwrap_or(repo_name);
            let desc = entry.map(|e| e.1.to_string()).unwrap_or_else(|| format!("Rules from {repo}"));
            let text = std::fs::read_to_string(&rules)?;
            let dest = dest_root.join(&name);
            force_remove(&dest);
            std::fs::create_dir_all(&dest)?;
            std::fs::write(dest.join("SKILL.md"), format!("---\nname: {name}\ndescription: {desc}\n---\n{text}"))?;
            return Ok(vec![name]);
        }

        // Prefer the SKILL.md matching the requested name; otherwise install all of them.
        let named = |f: &PathBuf| {
            let dir_name = f.parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let meta = std::fs::read_to_string(f).ok().and_then(|r| parse(&r).0);
            (dir_name, meta)
        };
        let chosen: Vec<PathBuf> = match &want {
            Some(w) => {
                let hit: Vec<PathBuf> = found
                    .iter()
                    .filter(|f| {
                        let (d, m) = named(f);
                        d.eq_ignore_ascii_case(w) || m.as_deref().is_some_and(|m| m.eq_ignore_ascii_case(w))
                    })
                    .cloned()
                    .collect();
                if hit.is_empty() {
                    found.sort_by_key(|f| f.components().count());
                    vec![found[0].clone()]
                } else {
                    hit
                }
            }
            None => found.clone(),
        };
        let mut names = vec![];
        for f in chosen {
            let src = f.parent().unwrap().to_path_buf();
            let (dir_name, meta) = named(&f);
            let name = if src == root { want.clone().or(meta).unwrap_or(repo_name.clone()) } else { meta.unwrap_or(dir_name) };
            let dest = dest_root.join(&name);
            force_remove(&dest);
            copy_dir(&src, &dest)?;
            names.push(name);
        }
        Ok(names)
    })();
    force_remove(&tmp);
    result
}

pub fn remove(name: &str) -> Result<()> {
    let dir = home().join("skills").join(name);
    if !dir.is_dir() {
        bail!("\"{name}\" isn't installed in {} (bundled and project skills can't be removed here)", home().join("skills").display());
    }
    force_remove(&dir);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter() {
        let (n, d, b) = parse("---\nname: x\ndescription: >\n  multi\n  line\n---\nBody here\n");
        assert_eq!(n.as_deref(), Some("x"));
        assert_eq!(d.as_deref(), Some("multi line"));
        assert_eq!(b, "Body here\n");
        let bundled = list(Path::new("."));
        assert!(bundled.iter().any(|s| s.name == "ponytail-lite" && !s.description.is_empty()));
    }
}
