//! Native "graphify": a fast code knowledge graph (files, symbols, imports) so the agent can
//! orient itself in large repos without reading everything. Output lives in `.rustard/`:
//! `graph.json` and `GRAPH_REPORT.md`. If the real graphify (github.com/safishamsi/graphify)
//! has produced `graphify-out/GRAPH_REPORT.md`, `report` prefers that richer output.

use super::rel;
use anyhow::{Result, bail};
use ignore::WalkBuilder;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

#[derive(Serialize, Deserialize, Default)]
pub struct Graph {
    pub files: BTreeMap<String, FileNode>,
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct FileNode {
    pub lang: String,
    pub lines: usize,
    pub symbols: Vec<(String, usize)>,
    /// Resolved project files this file imports.
    pub imports: Vec<String>,
    /// Unresolved / external imports (packages).
    pub external: Vec<String>,
}

struct Lang {
    name: &'static str,
    exts: &'static [&'static str],
    imports: Vec<Regex>,
    symbols: Vec<Regex>,
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

static LANGS: LazyLock<Vec<Lang>> = LazyLock::new(|| {
    vec![
        Lang {
            name: "js/ts",
            exts: &["js", "mjs", "cjs", "jsx", "ts", "tsx", "mts", "cts", "vue", "svelte"],
            imports: vec![
                re(r#"(?m)^\s*import\s+(?:[^'";]*?\s+from\s+)?['"]([^'"]+)['"]"#),
                re(r#"(?m)^\s*export\s+[^'";]*?\s+from\s+['"]([^'"]+)['"]"#),
                re(r#"require\(\s*['"]([^'"]+)['"]\s*\)"#),
                re(r#"import\(\s*['"]([^'"]+)['"]\s*\)"#),
            ],
            symbols: vec![
                re(r"(?m)^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?function\s*\*?\s*([A-Za-z_$][\w$]*)"),
                re(r"(?m)^\s*(?:export\s+)?(?:default\s+)?(?:abstract\s+)?class\s+([A-Za-z_$][\w$]*)"),
                re(r"(?m)^\s*export\s+(?:const|let|var)\s+([A-Za-z_$][\w$]*)"),
                re(r"(?m)^\s*(?:export\s+)?(?:interface|type|enum)\s+([A-Za-z_$][\w$]*)"),
            ],
        },
        Lang {
            name: "python",
            exts: &["py", "pyi"],
            imports: vec![re(r"(?m)^\s*from\s+([\w.]+)\s+import"), re(r"(?m)^\s*import\s+([\w.]+)")],
            symbols: vec![re(r"(?m)^\s*(?:async\s+)?def\s+(\w+)"), re(r"(?m)^\s*class\s+(\w+)")],
        },
        Lang {
            name: "rust",
            exts: &["rs"],
            imports: vec![
                re(r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;"),
                re(r"(?m)^\s*(?:pub\s+)?use\s+((?:crate|super|self)::\w+|\w+)"),
            ],
            symbols: vec![
                re(r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+(\w+)"),
                re(r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?(?:struct|enum|trait|type|union)\s+(\w+)"),
            ],
        },
        Lang {
            name: "go",
            exts: &["go"],
            imports: vec![re(r#"(?m)^\s*import\s+(?:\w+\s+)?"([^"]+)""#), re(r#"(?m)^\s+(?:\w+\s+)?"([^"]+)"\s*$"#)],
            symbols: vec![re(r"(?m)^func\s+(?:\([^)]*\)\s*)?(\w+)"), re(r"(?m)^type\s+(\w+)")],
        },
        Lang {
            name: "java/kotlin/c#",
            exts: &["java", "kt", "kts", "cs", "scala"],
            imports: vec![re(r"(?m)^\s*import\s+(?:static\s+)?([\w.]+)"), re(r"(?m)^\s*using\s+([\w.]+)\s*;")],
            symbols: vec![
                re(r"\b(?:class|interface|enum|record|object)\s+(\w+)"),
                re(r"(?m)^\s*(?:public|private|protected|internal)?\s*(?:static\s+)?fun\s+(\w+)"),
            ],
        },
        Lang {
            name: "c/c++",
            exts: &["c", "h", "cc", "cpp", "cxx", "hpp", "hh"],
            imports: vec![re(r#"(?m)^\s*#\s*include\s*["<]([^">]+)[">]"#)],
            symbols: vec![
                re(r"(?m)^\s*(?:class|struct|enum)\s+(\w+)\s*[{:]"),
                re(r"(?m)^[A-Za-z_][\w\s\*&:<>]*?\b(\w+)\s*\([^;{}]*\)\s*\{"),
            ],
        },
        Lang {
            name: "ruby",
            exts: &["rb"],
            imports: vec![re(r#"(?m)^\s*require(?:_relative)?\s+['"]([^'"]+)['"]"#)],
            symbols: vec![re(r"(?m)^\s*def\s+(?:self\.)?(\w+[?!]?)"), re(r"(?m)^\s*(?:class|module)\s+(\w+)")],
        },
        Lang {
            name: "php",
            exts: &["php"],
            imports: vec![re(r#"(?m)^\s*(?:require|include)(?:_once)?\s*\(?\s*['"]([^'"]+)['"]"#), re(r"(?m)^\s*use\s+([\w\\]+)")],
            symbols: vec![re(r"(?m)^\s*(?:abstract\s+|final\s+)?class\s+(\w+)"), re(r"(?m)function\s+(\w+)")],
        },
        Lang {
            name: "lua",
            exts: &["lua", "luau"],
            imports: vec![re(r#"require\s*\(?\s*['"]([^'"]+)['"]"#)],
            symbols: vec![re(r"(?m)^\s*(?:local\s+)?function\s+([\w.:]+)")],
        },
        Lang {
            name: "swift/dart",
            exts: &["swift", "dart"],
            imports: vec![re(r#"(?m)^\s*import\s+['"]?([\w./:]+)['"]?"#)],
            symbols: vec![re(r"\b(?:func|class|struct|protocol|enum|extension|mixin)\s+(\w+)")],
        },
    ]
});

const MAX_FILES: usize = 8000;

fn line_of(text: &str, byte: usize) -> usize {
    text[..byte].bytes().filter(|&b| b == b'\n').count() + 1
}

fn resolve(spec: &str, from: &str, lang: &str, files: &HashSet<String>) -> Option<String> {
    let dir = from.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let join = |base: &str, p: &str| -> String {
        let mut parts: Vec<&str> = if base.is_empty() { vec![] } else { base.split('/').collect() };
        for seg in p.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                s => parts.push(s),
            }
        }
        parts.join("/")
    };
    let exts = ["", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".py", ".rb", ".lua", ".luau", ".go", ".rs", ".h", ".hpp", ".php", ".dart"];
    let try_base = |base: String| -> Option<String> {
        for e in exts {
            let c = format!("{base}{e}");
            if files.contains(&c) {
                return Some(c);
            }
        }
        for idx in ["/index.ts", "/index.tsx", "/index.js", "/__init__.py", "/mod.rs", "/init.lua", "/init.luau"] {
            let c = format!("{base}{idx}");
            if files.contains(&c) {
                return Some(c);
            }
        }
        None
    };
    match lang {
        "rust" => {
            let stem = from.rsplit('/').next().unwrap_or("");
            let mod_dir =
                if ["main.rs", "lib.rs", "mod.rs"].contains(&stem) { dir.to_string() } else { from.trim_end_matches(".rs").to_string() };
            if let Some(m) = spec.strip_prefix("crate::") {
                let root = from.split("/src/").next().filter(|r| *r != from).map(|r| format!("{r}/src")).unwrap_or_else(|| "src".into());
                return try_base(join(&root, m));
            }
            if let Some(m) = spec.strip_prefix("super::") {
                return try_base(join(dir, m));
            }
            if spec.contains("::") {
                return None;
            }
            try_base(join(&mod_dir, spec)).or_else(|| try_base(join(dir, spec)))
        }
        "python" => {
            let dots = spec.chars().take_while(|&c| c == '.').count();
            let rest = spec[dots..].replace('.', "/");
            if dots > 0 {
                let mut base = dir.to_string();
                for _ in 1..dots {
                    base = base.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_default();
                }
                return try_base(join(&base, &rest));
            }
            try_base(rest.clone()).or_else(|| try_base(join(dir, &rest))).or_else(|| try_base(format!("src/{rest}")))
        }
        "java/kotlin/c#" => {
            let p = spec.replace('.', "/");
            files.iter().find(|f| f.contains(&p) && f.rsplit_once('.').is_some_and(|(b, _)| b.ends_with(&p))).cloned()
        }
        "lua" => {
            let p = spec.replace('.', "/");
            try_base(p.clone()).or_else(|| try_base(join(dir, &p)))
        }
        _ => {
            if spec.starts_with('.') || lang == "c/c++" || lang == "ruby" || lang == "php" {
                try_base(join(dir, spec)).or_else(|| if lang == "c/c++" { try_base(spec.to_string()) } else { None })
            } else if let Some(p) = spec.strip_prefix("@/").or_else(|| spec.strip_prefix("~/")) {
                try_base(format!("src/{p}"))
            } else {
                None
            }
        }
    }
}

fn package_name(spec: &str, lang: &str) -> String {
    match lang {
        "js/ts" if spec.starts_with('@') => spec.splitn(3, '/').take(2).collect::<Vec<_>>().join("/"),
        "js/ts" => spec.split('/').next().unwrap_or(spec).to_string(),
        "python" | "lua" => spec.trim_start_matches('.').split('.').next().unwrap_or(spec).to_string(),
        "rust" => spec.split("::").next().unwrap_or(spec).to_string(),
        _ => spec.to_string(),
    }
}

pub fn build(cwd: &Path) -> Result<Graph> {
    let mut paths = vec![];
    for e in WalkBuilder::new(cwd).hidden(true).build().filter_map(|e| e.ok()) {
        if !e.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let p = e.into_path();
        let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        if let Some(li) = LANGS.iter().position(|l| l.exts.contains(&ext.as_str())) {
            paths.push((rel(cwd, &p), p, li));
            if paths.len() >= MAX_FILES {
                break;
            }
        }
    }
    let set: HashSet<String> = paths.iter().map(|(r, _, _)| r.clone()).collect();
    let mut g = Graph::default();
    for (r, p, li) in &paths {
        let lang = &LANGS[*li];
        let Ok(raw) = std::fs::read_to_string(p) else { continue };
        let text = raw.trim_start_matches('\u{feff}').to_string();
        if text.len() > 1_500_000 {
            continue;
        }
        let mut node = FileNode { lang: lang.name.into(), lines: text.lines().count(), ..Default::default() };
        for rx in &lang.symbols {
            for c in rx.captures_iter(&text) {
                let m = c.get(1).unwrap();
                let name = m.as_str().to_string();
                if !["if", "for", "while", "switch", "return", "main"].contains(&name.as_str()) || name == "main" {
                    node.symbols.push((name, line_of(&text, m.start())));
                }
            }
        }
        node.symbols.sort_by_key(|s| s.1);
        node.symbols.dedup();
        let mut imps = HashSet::new();
        let mut ext = HashSet::new();
        for rx in &lang.imports {
            for c in rx.captures_iter(&text) {
                let spec = c[1].trim();
                match resolve(spec, r, lang.name, &set) {
                    Some(f) if f != *r => {
                        imps.insert(f);
                    }
                    Some(_) => {}
                    None if !spec.starts_with('.') => {
                        ext.insert(package_name(spec, lang.name));
                    }
                    None => {}
                }
            }
        }
        node.imports = imps.into_iter().collect();
        node.imports.sort();
        node.external = ext.into_iter().filter(|e| !e.is_empty() && !matches!(e.as_str(), "crate" | "self" | "super" | "std")).collect();
        node.external.sort();
        g.files.insert(r.clone(), node);
    }
    let dir = cwd.join(".rustard");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("graph.json"), serde_json::to_string(&g)?)?;
    std::fs::write(dir.join("GRAPH_REPORT.md"), report_text(&g))?;
    Ok(g)
}

fn load(cwd: &Path) -> Option<Graph> {
    serde_json::from_str(&std::fs::read_to_string(cwd.join(".rustard").join("graph.json")).ok()?).ok()
}

fn importers(g: &Graph) -> HashMap<&str, Vec<&str>> {
    let mut m: HashMap<&str, Vec<&str>> = HashMap::new();
    for (f, n) in &g.files {
        for i in &n.imports {
            m.entry(i.as_str()).or_default().push(f.as_str());
        }
    }
    m
}

pub fn report_text(g: &Graph) -> String {
    let imp = importers(g);
    let mut s = String::from("# Code graph report\n\n");
    let symbols: usize = g.files.values().map(|f| f.symbols.len()).sum();
    let edges: usize = g.files.values().map(|f| f.imports.len()).sum();
    s.push_str(&format!("{} source files · {} symbols · {} internal import edges\n\n", g.files.len(), symbols, edges));

    let mut langs: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for f in g.files.values() {
        let e = langs.entry(&f.lang).or_default();
        e.0 += 1;
        e.1 += f.lines;
    }
    s.push_str("## Languages\n");
    for (l, (n, lines)) in &langs {
        s.push_str(&format!("- {l}: {n} files, {lines} lines\n"));
    }

    let mut hubs: Vec<(&str, usize)> = imp.iter().map(|(f, v)| (*f, v.len())).collect();
    hubs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    s.push_str("\n## Hub files (most imported — change carefully)\n");
    for (f, n) in hubs.iter().take(15) {
        s.push_str(&format!("- {f} — imported by {n}\n"));
    }

    let mut entries: Vec<&str> = g
        .files
        .iter()
        .filter(|(f, n)| {
            !imp.contains_key(f.as_str())
                && (!n.imports.is_empty() || f.contains("main") || f.ends_with("index.ts") || f.ends_with("app.py"))
        })
        .map(|(f, _)| f.as_str())
        .collect();
    entries.sort_by_key(|f| (!f.contains("main") && !f.contains("index") && !f.contains("app"), f.len()));
    s.push_str("\n## Likely entry points (import others, imported by none)\n");
    for f in entries.iter().take(12) {
        s.push_str(&format!("- {f}\n"));
    }

    let mut ext: HashMap<&str, usize> = HashMap::new();
    for f in g.files.values() {
        for e in &f.external {
            *ext.entry(e.as_str()).or_default() += 1;
        }
    }
    let mut ext: Vec<_> = ext.into_iter().collect();
    ext.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    s.push_str("\n## Top external dependencies\n");
    for (e, n) in ext.iter().take(20) {
        s.push_str(&format!("- {e} ({n} files)\n"));
    }

    let mut dirs: BTreeMap<String, (usize, Vec<&str>)> = BTreeMap::new();
    for (f, n) in &g.files {
        let d = f.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_else(|| ".".into());
        let e = dirs.entry(d).or_default();
        e.0 += 1;
        for (sym, _) in n.symbols.iter().take(3) {
            if e.1.len() < 6 {
                e.1.push(sym);
            }
        }
    }
    s.push_str("\n## Directory map\n");
    for (d, (n, syms)) in dirs.iter().take(60) {
        s.push_str(&format!("- {d}/ ({n} files){}\n", if syms.is_empty() { String::new() } else { format!(": {}", syms.join(", ")) }));
    }
    let orphans = g.files.iter().filter(|(f, n)| n.imports.is_empty() && !imp.contains_key(f.as_str())).count();
    s.push_str(&format!("\n{orphans} files have no internal imports in either direction.\n"));
    s
}

pub fn query(g: &Graph, q: &str) -> String {
    let ql = q.to_lowercase();
    let imp = importers(g);
    let mut out = vec![];
    let file_hits: Vec<&String> = g.files.keys().filter(|f| f.to_lowercase().contains(&ql)).take(8).collect();
    for f in &file_hits {
        let n = &g.files[*f];
        out.push(format!("FILE {f} ({}, {} lines)", n.lang, n.lines));
        if !n.symbols.is_empty() {
            let syms: Vec<String> = n.symbols.iter().take(25).map(|(s, l)| format!("{s}:{l}")).collect();
            out.push(format!("  defines: {}", syms.join(", ")));
        }
        if !n.imports.is_empty() {
            out.push(format!("  imports: {}", n.imports.join(", ")));
        }
        if let Some(by) = imp.get(f.as_str()) {
            out.push(format!("  imported by: {}", by.join(", ")));
        }
        if !n.external.is_empty() {
            out.push(format!("  packages: {}", n.external.join(", ")));
        }
    }
    let mut sym_hits = 0;
    for (f, n) in &g.files {
        for (s, l) in &n.symbols {
            if s.to_lowercase().contains(&ql) && sym_hits < 30 {
                sym_hits += 1;
                let by = imp.get(f.as_str()).map(|v| v.len()).unwrap_or(0);
                out.push(format!("SYMBOL {s} — {f}:{l} (file imported by {by})"));
            }
        }
    }
    if out.is_empty() { format!("Nothing in the graph matches \"{q}\". Try grep.") } else { out.join("\n") }
}

pub fn run(cwd: &Path, action: &str, q: Option<&str>) -> Result<String> {
    match action {
        "build" => {
            let g = build(cwd)?;
            let edges: usize = g.files.values().map(|f| f.imports.len()).sum();
            Ok(format!(
                "Indexed {} files ({} symbols, {} import edges). Report: .rustard/GRAPH_REPORT.md\n\n{}",
                g.files.len(),
                g.files.values().map(|f| f.symbols.len()).sum::<usize>(),
                edges,
                report_text(&g).lines().take(40).collect::<Vec<_>>().join("\n")
            ))
        }
        "report" => {
            let real = cwd.join("graphify-out").join("GRAPH_REPORT.md");
            if let Ok(t) = std::fs::read_to_string(&real) {
                return Ok(format!("(from graphify-out/GRAPH_REPORT.md)\n\n{t}"));
            }
            let g = match load(cwd) {
                Some(g) => g,
                None => build(cwd)?,
            };
            Ok(report_text(&g))
        }
        "query" => {
            let Some(q) = q.filter(|q| !q.trim().is_empty()) else { bail!("query needs a \"query\" string") };
            let g = match load(cwd) {
                Some(g) => g,
                None => build(cwd)?,
            };
            Ok(query(&g, q.trim()))
        }
        other => bail!("unknown graphify action \"{other}\" (use build, report or query)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_of_this_repo() {
        let cwd = std::env::current_dir().unwrap();
        let g = build(&cwd).unwrap();
        let main = &g.files["src/main.rs"];
        assert!(main.imports.iter().any(|i| i == "src/agent.rs"), "{:?}", main.imports);
        let agent = &g.files["src/agent.rs"];
        assert!(agent.symbols.iter().any(|(s, _)| s == "context_window"));
        assert!(agent.external.iter().any(|e| e == "serde_json"), "{:?}", agent.external);
        assert!(query(&g, "context_window").contains("src/agent.rs"));
        assert!(report_text(&g).contains("Hub files"));
    }
}
