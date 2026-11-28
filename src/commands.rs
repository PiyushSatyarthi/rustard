//! Slash commands, shared by the REPL and the TUI. Each returns plain text lines.

use crate::agent::Agent;
use crate::config::config_path;
use crate::message::Role;
use crate::providers;
use crate::session::ago;
use anyhow::Result;

pub struct Outcome {
    pub lines: Vec<String>,
    pub quit: bool,
    /// Text to put back into the input box (e.g. the prompt that was rewound).
    pub refill: Option<String>,
    /// A prompt the front-end should send to the agent (e.g. `/<skill> args`).
    pub submit: Option<String>,
}

impl Outcome {
    fn lines(lines: Vec<String>) -> Self {
        Self { lines, quit: false, refill: None, submit: None }
    }
}

pub const HELP: &str = "\
Conversation & history
  /new                     start a new session
  /sessions [n]            list sessions (this project first)
  /resume <n|id>           resume a session from the list (or by id prefix)
  /rename <title>          rename this session
  /pin-session             pin/unpin this session to the top of the list
  /delete <n|id>           delete a session
  /search <text>           full-text search across all sessions
  /rewind [n] [--files]    go back n turns (default 1); --files also reverts file changes
  /tree                    show this session's branches
  /checkout <id|name>      switch to a branch (leaf id prefix or branch name)
  /branch <name>           name the current position
  /export [file]           export this conversation to Markdown
  /compact                 summarize older messages to free context (originals stay in /tree)
Providers & models
  /providers               list providers (✓ = key available)
  /provider <name>         switch provider; the conversation continues
  /model [name]            show or set the model for the current provider
  /models                  list models the current provider offers
  /key <provider> <key>    save an API key to the config file
Context & files
  /pin <path>              keep a file's current content in context every turn
  /unpin <path|all>        remove pinned files
  /context                 show context usage and pinned files
  /undo                    revert the last file change
  /graphify [query]        build the code graph, or query it (files, symbols, imports)
Skills
  /skills                  list installed skills (● = active)
  /skills store            browse the skill store
  /skills install <x>      install from the store, owner/repo, or a git URL
  /skills remove <name>    uninstall a skill
  /skill <name>            pin/unpin a skill into every request
  /ponytail                toggle minimal-code mode
  /<skill-name> [task]     run a task with that skill
Settings
  /auto                    toggle auto-approve for writes and shell
  /thinking                toggle showing reasoning (REPL)
  /code                    toggle showing code as it's typed (REPL)
  /reasoning               toggle Anthropic extended thinking
  /usage  /config  /exit";

fn short(id: &str) -> &str {
    &id[..8.min(id.len())]
}

fn fmt_k(n: u64) -> String {
    if n >= 1000 { format!("{:.1}k", n as f64 / 1000.0) } else { n.to_string() }
}

fn session_ref(a: &Agent, arg: &str) -> String {
    match arg.parse::<usize>() {
        Ok(n) if n >= 1 && n <= a.last_list.len() => a.last_list[n - 1].clone(),
        _ => arg.to_string(),
    }
}

pub async fn run(line: &str, a: &mut Agent) -> Result<Outcome> {
    let line = line.trim();
    let (cmd, arg) = match line[1..].split_once(char::is_whitespace) {
        Some((c, r)) => (c, r.trim()),
        None => (&line[1..], ""),
    };
    let mut out: Vec<String> = vec![];
    match cmd {
        "help" | "h" | "?" => out.extend(HELP.lines().map(String::from)),
        "exit" | "quit" | "q" => return Ok(Outcome { lines: vec![], quit: true, refill: None, submit: None }),

        // ----- sessions -----
        "new" | "clear" => {
            a.new_session();
            out.push("✓ new session".into());
        }
        "sessions" | "ls" => {
            let limit = arg.parse().unwrap_or(20);
            let list = a.store.as_ref().map(|s| s.list(&a.project, limit)).transpose()?.unwrap_or_default();
            a.last_list = list.iter().map(|s| s.id.clone()).collect();
            if list.is_empty() {
                out.push("No sessions yet.".into());
            }
            let mut other_header = false;
            for (i, s) in list.iter().enumerate() {
                if s.project != a.project && !other_header {
                    out.push("  ── other projects ──".into());
                    other_header = true;
                }
                let cur = if a.session_id.as_deref() == Some(&s.id) { "●" } else { " " };
                let pin = if s.pinned { "📌 " } else { "" };
                let proj = if s.project != a.project {
                    format!(
                        "  [{}]",
                        std::path::Path::new(&s.project).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()
                    )
                } else {
                    String::new()
                };
                out.push(format!("{cur}{:>3}. {pin}{}  · {} msgs · {} · {}{proj}", i + 1, s.title, s.count, ago(s.updated), short(&s.id)));
            }
            out.push("Resume with /resume <n>".into());
        }
        "resume" | "r" => {
            let info = if arg.is_empty() { a.resume_latest()? } else { Some(a.resume(&session_ref(a, arg))?) };
            match info {
                None => out.push("No session in this project yet.".into()),
                Some(s) => {
                    out.push(format!("✓ resumed \"{}\" ({} messages on this branch)", s.title, a.history.len()));
                    for m in a.history.iter().filter(|m| m.role == Role::User).rev().take(3).collect::<Vec<_>>().into_iter().rev() {
                        let t: String = m.content.chars().take(100).collect();
                        out.push(format!("  › {t}"));
                    }
                }
            }
        }
        "rename" => {
            if arg.is_empty() {
                out.push("usage: /rename <title>".into());
            } else {
                a.rename(arg)?;
                out.push(format!("✓ renamed to \"{arg}\""));
            }
        }
        "pin-session" => {
            let sid = a.session_id.clone().ok_or_else(|| anyhow::anyhow!("no saved session yet"))?;
            let p = a.store.as_ref().unwrap().toggle_pin(&sid)?;
            out.push(if p { "✓ session pinned".into() } else { "✓ session unpinned".into() });
        }
        "delete" => {
            let target = session_ref(a, arg);
            if target.is_empty() {
                out.push("usage: /delete <n|id>".into());
            } else {
                let st = a.store.as_ref().ok_or_else(|| anyhow::anyhow!("history unavailable"))?;
                let info = st.get(&target)?;
                st.delete(&info.id)?;
                if a.session_id.as_deref() == Some(&info.id) {
                    a.new_session();
                }
                out.push(format!("✓ deleted \"{}\"", info.title));
            }
        }
        "search" => {
            let st = a.store.as_ref().ok_or_else(|| anyhow::anyhow!("history unavailable"))?;
            let hits = st.search(arg, 20)?;
            if hits.is_empty() {
                out.push("No matches.".into());
            }
            for (sid, title, snip) in hits {
                out.push(format!("{}  {}: {}", short(&sid), title, snip.replace('\n', " ")));
            }
        }
        "rewind" => {
            let files = arg.contains("--files");
            let n = arg.split_whitespace().find_map(|w| w.parse().ok()).unwrap_or(1);
            let msg = a.rewind(n, files)?;
            let refill = msg.split("Rewound prompt was: \"").nth(1).map(|s| s.trim_end_matches('"').to_string());
            return Ok(Outcome { lines: vec![msg], quit: false, refill, submit: None });
        }
        "tree" | "branches" => {
            let sid = a.session_id.clone().ok_or_else(|| anyhow::anyhow!("no saved session yet"))?;
            let st = a.store.as_ref().unwrap();
            let names = st.branches(&sid)?;
            let head = a.node_ids.last().cloned().unwrap_or_default();
            let leaves = st.leaves(&sid)?;
            out.push(format!("Branches of \"{}\" (● = current):", a.title));
            for l in &leaves {
                let mark = if l.id == head { "●" } else { " " };
                let label: Vec<&str> = names.iter().filter(|(_, n)| *n == l.id).map(|(n, _)| n.as_str()).collect();
                let label = if label.is_empty() { String::new() } else { format!(" [{}]", label.join(", ")) };
                let t: String = l.last_user.chars().take(70).collect();
                out.push(format!(" {mark} {}{label}  {} msgs · {} · \"{t}\"", short(&l.id), l.messages, ago(l.ts)));
            }
            if !head.is_empty() && !leaves.iter().any(|l| l.id == head) {
                out.push(format!(" ● you are at {} (mid-branch; your next message starts a new branch)", short(&head)));
            }
            out.push("Switch with /checkout <id|name>".into());
        }
        "checkout" | "co" => {
            if arg.is_empty() {
                out.push("usage: /checkout <id|branch-name>".into());
            } else {
                out.push(a.checkout(arg)?);
            }
        }
        "branch" => {
            if arg.is_empty() {
                out.push("usage: /branch <name>".into());
            } else {
                a.name_branch(arg)?;
                out.push(format!("✓ named this point \"{arg}\""));
            }
        }
        "export" => {
            let file = if arg.is_empty() {
                format!("rustard-{}.md", a.session_id.as_deref().map(short).unwrap_or("session"))
            } else {
                arg.to_string()
            };
            let mut md = format!("# {}\n\n", a.title);
            for m in &a.history {
                match m.role {
                    Role::User => md.push_str(&format!("## You\n\n{}\n\n", m.content)),
                    Role::Assistant => {
                        let who = m.model.clone().unwrap_or_else(|| "assistant".into());
                        if !m.content.is_empty() {
                            md.push_str(&format!("## {who}\n\n{}\n\n", m.content));
                        }
                        for t in &m.tool_calls {
                            md.push_str(&format!("> tool `{}` {}\n\n", t.name, t.arguments.chars().take(300).collect::<String>()));
                        }
                    }
                    Role::Tool => md.push_str(&format!("```\n{}\n```\n\n", m.content.chars().take(1500).collect::<String>())),
                    Role::System => {}
                }
            }
            let path = crate::tools::resolve(&a.cwd, &file);
            std::fs::write(&path, md)?;
            out.push(format!("✓ exported to {}", path.display()));
        }

        // ----- providers -----
        "providers" => {
            for (name, p) in a.cfg.all_providers() {
                let has_key = p.key_env.is_none() || a.cfg.resolve(Some(&name)).is_ok_and(|r| !r.api_key.is_empty());
                let mark = if has_key { "✓" } else { "·" };
                let cur = if name == a.cfg.provider { "  ← current" } else { "" };
                let model = a.cfg.models.get(&name).cloned().unwrap_or(p.model.clone());
                out.push(format!("{mark} {name:<12} {model}{cur}"));
            }
        }
        "provider" => {
            if arg.is_empty() {
                out.push(a.cfg.provider.clone());
            } else {
                let r = a.cfg.resolve(Some(arg))?;
                a.cfg.provider = arg.to_string();
                a.cfg.save()?;
                a.last_context = 0;
                out.push(format!("✓ {} / {} (conversation continues)", r.name, r.model));
                if r.api_key.is_empty() && r.key_env.is_some() {
                    out.push(format!("No key yet: /key {} <key>", r.name));
                }
            }
        }
        "model" => {
            if arg.is_empty() {
                out.push(a.cfg.resolve(None)?.model);
            } else {
                let prov = a.cfg.provider.clone();
                a.cfg.models.insert(prov.clone(), arg.to_string());
                a.cfg.save()?;
                out.push(format!("✓ {prov} / {arg}"));
            }
        }
        "models" => {
            let p = a.cfg.resolve(None)?;
            let ids = providers::list_models(&a.client, &p).await?;
            for id in &ids {
                out.push(format!("{id}{}", if *id == p.model { "  ← current" } else { "" }));
            }
            out.push(format!("{} models · set with /model <id>", ids.len()));
        }
        "key" => {
            let mut it = arg.split_whitespace();
            match (it.next(), it.next()) {
                (Some(prov), Some(key)) => {
                    a.cfg.resolve(Some(prov))?;
                    a.cfg.keys.insert(prov.to_string(), key.to_string());
                    a.cfg.save()?;
                    out.push(format!("✓ saved key for {prov} in {}", config_path().display()));
                }
                _ => out.push("usage: /key <provider> <api-key>".into()),
            }
        }

        // ----- context -----
        "pin" => {
            let p = crate::tools::resolve(&a.cwd, arg);
            if arg.is_empty() || !p.is_file() {
                out.push("usage: /pin <existing file>".into());
            } else if a.toggle_pin(&p) {
                out.push(format!("✓ pinned {}", crate::tools::rel(&a.cwd, &p)));
            } else {
                out.push(format!("✓ unpinned {}", crate::tools::rel(&a.cwd, &p)));
            }
        }
        "unpin" => {
            if arg == "all" || arg.is_empty() {
                a.pinned.clear();
                out.push("✓ unpinned all files".into());
            } else {
                let p = crate::tools::resolve(&a.cwd, arg);
                a.pinned.retain(|x| x != &p);
                out.push(format!("✓ unpinned {arg}"));
            }
        }
        "context" | "ctx" => {
            let (used, window) = a.context_usage();
            out.push(format!("context: ~{} / {} tokens ({:.0}%)", fmt_k(used), fmt_k(window), used as f64 * 100.0 / window as f64));
            out.push(format!("messages on this branch: {}", a.history.len()));
            if a.pinned.is_empty() {
                out.push("no pinned files (use /pin <file>, or Space in the TUI file tree)".into());
            }
            for p in &a.pinned {
                let size = p.metadata().map(|m| m.len()).unwrap_or(0);
                out.push(format!("  ◆ {}  (~{} tokens)", crate::tools::rel(&a.cwd, p), fmt_k(size / 4)));
            }
        }
        "undo" => out.push(a.undo_last()?),
        "compact" => {
            let token = tokio_util::sync::CancellationToken::new();
            out.push(a.compact(&token).await?);
        }
        "graphify" | "graph" => {
            let cwd = a.cwd.clone();
            let (action, q) = match arg {
                "" | "build" => ("build", None),
                "report" => ("report", None),
                q => ("query", Some(q.trim_start_matches("query ").to_string())),
            };
            let text = tokio::task::spawn_blocking(move || crate::tools::graph::run(&cwd, action, q.as_deref())).await??;
            out.extend(text.lines().take(60).map(String::from));
        }
        "skills" => {
            let mut parts = arg.splitn(2, char::is_whitespace);
            match (parts.next().unwrap_or(""), parts.next().map(str::trim)) {
                ("store", _) | ("search", _) => {
                    let installed: Vec<String> = crate::skills::list(&a.cwd).into_iter().map(|s| s.name).collect();
                    out.push("Skill store (install with /skills install <name>):".into());
                    for (name, desc, repo, _) in crate::skills::REGISTRY {
                        let mark = if installed.iter().any(|n| n.eq_ignore_ascii_case(name)) { "✓" } else { " " };
                        out.push(format!(" {mark} {name:<16} {desc}  ({repo})"));
                    }
                    out.push("Any GitHub repo with a SKILL.md works too: /skills install owner/repo".into());
                }
                ("install", Some(spec)) if !spec.is_empty() => {
                    let spec = spec.to_string();
                    let names = tokio::task::spawn_blocking(move || crate::skills::install(&spec)).await??;
                    out.push(format!("✓ installed {}", names.join(", ")));
                    out.push(
                        "Activate one for every request with /skill <name>, or just ask; the agent loads skills when relevant.".into(),
                    );
                }
                ("remove", Some(name)) | ("uninstall", Some(name)) if !name.is_empty() => {
                    crate::skills::remove(name)?;
                    a.active_skills.retain(|s| s != name);
                    out.push(format!("✓ removed {name}"));
                }
                _ => {
                    for s in crate::skills::list(&a.cwd) {
                        let mark = if a.active_skills.contains(&s.name) { "●" } else { " " };
                        out.push(format!(" {mark} {:<18} {}  [{}]", s.name, s.description, s.source));
                    }
                    out.push("/skill <name> toggles a skill · /skills store browses more".into());
                }
            }
        }
        "skill" => {
            if arg.is_empty() {
                out.push("usage: /skill <name>   (see /skills)".into());
            } else if let Some(s) = crate::skills::get(&a.cwd, arg) {
                if let Some(i) = a.active_skills.iter().position(|n| *n == s.name) {
                    a.active_skills.remove(i);
                    out.push(format!("✓ {} is off", s.name));
                } else {
                    out.push(format!("✓ {} is on for every request in this session", s.name));
                    a.active_skills.push(s.name);
                }
            } else {
                out.push(format!("no skill named \"{arg}\" (see /skills)"));
            }
        }
        "ponytail" => {
            let name = if crate::skills::get(&a.cwd, "ponytail").is_some() { "ponytail" } else { "ponytail-lite" };
            if let Some(i) = a.active_skills.iter().position(|n| n.starts_with("ponytail")) {
                a.active_skills.remove(i);
                out.push("✓ ponytail mode off".into());
            } else {
                a.active_skills.push(name.to_string());
                out.push(format!("✓ ponytail mode on ({name}): smallest correct change, no over-engineering"));
            }
        }

        // ----- settings -----
        "auto" => {
            a.cfg.auto_approve = !a.cfg.auto_approve;
            out.push(format!("auto-approve {}", if a.cfg.auto_approve { "ON" } else { "OFF" }));
        }
        "thinking" => {
            a.cfg.show_thinking = !a.cfg.show_thinking;
            a.cfg.save()?;
            out.push(format!("show reasoning: {}", a.cfg.show_thinking));
        }
        "code" => {
            a.cfg.show_code = !a.cfg.show_code;
            a.cfg.save()?;
            out.push(format!("show live code: {}", a.cfg.show_code));
        }
        "reasoning" => {
            a.cfg.thinking = !a.cfg.thinking;
            a.cfg.save()?;
            out.push(format!("Anthropic extended thinking: {}", a.cfg.thinking));
        }
        "usage" => out.push(format!("{} in · {} out tokens this run", fmt_k(a.usage.0), fmt_k(a.usage.1))),
        "config" => out.push(config_path().display().to_string()),
        _ => {
            if let Some(skill) = crate::skills::get(&a.cwd, cmd) {
                let task = if arg.is_empty() { "Apply it to the current context.".to_string() } else { arg.to_string() };
                let mut o = Outcome::lines(vec![]);
                o.submit = Some(format!("Use the \"{}\" skill (load it with use_skill first). Task: {task}", skill.name));
                return Ok(o);
            }
            out.push(format!("unknown command /{cmd} (try /help)"))
        }
    }
    Ok(Outcome::lines(out))
}
