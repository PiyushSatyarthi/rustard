use crate::config::Config;
use crate::diff;
use crate::events::{Answer, Approvals, Bus, Decision, Event, emit};
use crate::message::{Message, Role, ToolCall};
use crate::providers::{self, Delta, Request};
use crate::session::{SessionInfo, Store, new_id};
use crate::stream::{FieldStream, ThinkFilter};
use crate::tools::{self, Ctx};
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

pub struct Agent {
    pub cfg: Config,
    pub cwd: PathBuf,
    /// Project key used to group sessions (git root, or the working directory).
    pub project: String,
    pub bus: Bus,
    pub approvals: Approvals,
    pub client: reqwest::Client,
    /// Active conversation (root → head); `node_ids[i]` is the stored node of `history[i]`.
    pub history: Vec<Message>,
    pub node_ids: Vec<String>,
    pub store: Option<Store>,
    pub session_id: Option<String>,
    pub title: String,
    /// Files whose current content is included in every request.
    pub pinned: Vec<PathBuf>,
    /// Tools the user approved with "always" for this session.
    pub always: HashSet<String>,
    /// (path, content before the change; None = file didn't exist)
    pub undo: Vec<(PathBuf, Option<String>)>,
    pub usage: (u64, u64),
    /// Prompt + completion tokens of the latest request: what the context currently holds.
    pub last_context: u64,
    /// Session ids from the last /sessions listing, for `/resume <n>`.
    pub last_list: Vec<String>,
    /// Skills whose full instructions are included in every request (`/skill`, `/ponytail`).
    pub active_skills: Vec<String>,
    /// Persistent shell state: working directory and background jobs.
    pub shell: std::sync::Arc<tools::shell::ShellManager>,
    /// The agent's current task checklist.
    pub todos: Vec<crate::events::TodoItem>,
}

/// A tool call being assembled from streamed deltas.
struct Pending {
    id: String,
    name: String,
    args: String,
    started: bool,
    path: FieldStream,
    body: FieldStream,
    old: FieldStream,
    old_sent: bool,
}

impl Pending {
    fn new() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            args: String::new(),
            started: false,
            path: FieldStream::new("path"),
            body: FieldStream::new("content"),
            old: FieldStream::new("old_string"),
            old_sent: false,
        }
    }
}

#[derive(Default)]
struct Turn {
    text: String,
    reasoning: String,
    calls: Vec<Pending>,
    keys: HashMap<String, usize>,
    last_key: Option<String>,
    think: ThinkFilter,
    thinking_blocks: Vec<Value>,
    usage: (u64, u64),
}

impl Turn {
    fn on(&mut self, d: Delta, bus: &Bus, cwd: &Path) {
        match d {
            Delta::Text(s) => {
                for (is_think, t) in self.think.feed(&s) {
                    self.push_text(is_think, t, bus);
                }
            }
            Delta::Thinking(s) => self.push_text(true, s, bus),
            Delta::ThinkingBlocks(b) => self.thinking_blocks = b,
            Delta::Usage { input, output } => {
                if input > 0 {
                    self.usage.0 = input;
                }
                if output > 0 {
                    self.usage.1 = output;
                }
            }
            Delta::Tool { index, id, name, args } => {
                let key = match (index, &id) {
                    (Some(i), _) => format!("#{i}"),
                    (None, Some(id)) => id.clone(),
                    (None, None) => self.last_key.clone().unwrap_or_else(|| "#0".into()),
                };
                self.last_key = Some(key.clone());
                let n = self.calls.len();
                let idx = *self.keys.entry(key).or_insert(n);
                if idx == n {
                    self.calls.push(Pending::new());
                }
                let c = &mut self.calls[idx];
                if let Some(id) = id
                    && c.id.is_empty()
                {
                    c.id = id;
                }
                if let Some(name) = name
                    && c.name.is_empty()
                {
                    c.name = name;
                }
                if !c.started && !c.name.is_empty() {
                    c.started = true;
                    if c.id.is_empty() {
                        c.id = format!("call_{}", new_id());
                    }
                    emit(bus, Event::ToolStart { id: c.id.clone(), name: c.name.clone() });
                }
                c.args.push_str(&args);
                stream_code(c, bus, cwd);
            }
        }
    }

    fn push_text(&mut self, is_think: bool, t: String, bus: &Bus) {
        if t.is_empty() {
            return;
        }
        if is_think {
            self.reasoning.push_str(&t);
            emit(bus, Event::Thinking { delta: t });
        } else {
            self.text.push_str(&t);
            emit(bus, Event::Text { delta: t });
        }
    }
}

/// Emits the file content the model is typing, before the tool call is even complete.
fn stream_code(c: &mut Pending, bus: &Bus, cwd: &Path) {
    let tool = match c.name.as_str() {
        "write_file" => "write",
        "edit_file" => "edit",
        _ => return,
    };
    c.path.feed(&c.args);
    if !c.path.done {
        return;
    }
    let path = tools::rel(cwd, &tools::resolve(cwd, &c.path.value));
    if tool == "edit" && !c.old_sent {
        c.old.feed(&c.args);
        if c.old.done {
            c.old_sent = true;
            emit(
                bus,
                Event::CodeStream {
                    id: c.id.clone(),
                    tool: tool.into(),
                    path: path.clone(),
                    delta: String::new(),
                    old: Some(c.old.value.clone()),
                },
            );
        }
    }
    let delta = c.body.feed(&c.args);
    if !delta.is_empty() {
        emit(bus, Event::CodeStream { id: c.id.clone(), tool: tool.into(), path, delta, old: None });
    }
}

/// Best-effort context window size by model name.
pub fn context_window(model: &str) -> u64 {
    let m = model.to_lowercase();
    if m.contains("gemini") || m.contains("gpt-4.1") {
        1_000_000
    } else if m.contains("claude") {
        200_000
    } else if m.contains("deepseek") || m.contains("mistral") {
        128_000
    } else {
        131_072
    }
}

fn project_key(cwd: &Path) -> String {
    let mut dir = Some(cwd);
    while let Some(d) = dir {
        if d.join(".git").exists() {
            return d.to_string_lossy().into_owned();
        }
        dir = d.parent();
    }
    cwd.to_string_lossy().into_owned()
}

impl Agent {
    pub fn new(cfg: Config, cwd: PathBuf, bus: Bus, approvals: Approvals) -> Self {
        let client = reqwest::Client::builder()
            .user_agent(concat!("rustard/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(std::time::Duration::from_secs(20))
            .build()
            .expect("http client");
        let store = match Store::open() {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("warning: session history disabled: {e:#}");
                None
            }
        };
        let cwd_for_shell = cwd.clone();
        Self {
            project: project_key(&cwd),
            cfg,
            cwd,
            bus,
            approvals,
            client,
            history: vec![],
            node_ids: vec![],
            store,
            session_id: None,
            title: "new session".into(),
            pinned: vec![],
            always: HashSet::new(),
            undo: vec![],
            usage: (0, 0),
            last_context: 0,
            last_list: vec![],
            active_skills: vec![],
            shell: std::sync::Arc::new(tools::shell::ShellManager::new(cwd_for_shell)),
            todos: vec![],
        }
    }

    // ---------- persistence ----------

    fn record(&mut self, m: Message) {
        if self.session_id.is_none() && m.role == Role::User {
            let title: String = m.content.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(60).collect();
            self.title = if title.is_empty() { "untitled".into() } else { title };
            if let Some(st) = &self.store {
                match st.create_session(&self.project, &self.title) {
                    Ok(id) => self.session_id = Some(id),
                    Err(e) => emit(&self.bus, Event::Log { msg: format!("could not create session: {e:#}") }),
                }
            }
        }
        let parent = self.node_ids.last().cloned();
        let id = match (&self.store, &self.session_id) {
            (Some(st), Some(sid)) => st.append(sid, parent.as_deref(), &m).unwrap_or_else(|e| {
                emit(&self.bus, Event::Log { msg: format!("could not save message: {e:#}") });
                new_id()
            }),
            _ => new_id(),
        };
        self.node_ids.push(id);
        self.history.push(m);
    }

    fn store(&self) -> Result<&Store> {
        self.store.as_ref().ok_or_else(|| anyhow!("session history is unavailable"))
    }

    fn sid(&self) -> Result<String> {
        self.session_id.clone().ok_or_else(|| anyhow!("no saved session yet (send a message first)"))
    }

    fn load_path(&mut self, head: Option<&str>) -> Result<()> {
        let path = match head {
            Some(h) => self.store()?.path_to(h)?,
            None => vec![],
        };
        self.node_ids = path.iter().map(|(id, _)| id.clone()).collect();
        self.history = path.into_iter().map(|(_, m)| m).collect();
        self.last_context = 0;
        self.undo.clear();
        Ok(())
    }

    pub fn new_session(&mut self) {
        self.session_id = None;
        self.title = "new session".into();
        self.history.clear();
        self.node_ids.clear();
        self.always.clear();
        self.undo.clear();
        self.last_context = 0;
    }

    pub fn resume(&mut self, prefix: &str) -> Result<SessionInfo> {
        let info = self.store()?.get(prefix)?;
        self.session_id = Some(info.id.clone());
        self.title = info.title.clone();
        self.always.clear();
        self.load_path(info.head.as_deref())?;
        Ok(info)
    }

    pub fn resume_latest(&mut self) -> Result<Option<SessionInfo>> {
        match self.store()?.latest(&self.project)? {
            Some(s) => self.resume(&s.id).map(Some),
            None => Ok(None),
        }
    }

    pub fn rename(&mut self, title: &str) -> Result<()> {
        self.store()?.rename(&self.sid()?, title)?;
        self.title = title.to_string();
        Ok(())
    }

    /// Moves back `n` user turns. The discarded messages stay in the tree as a branch.
    /// With `files`, file changes made in those turns are reverted too.
    pub fn rewind(&mut self, n: usize, files: bool) -> Result<String> {
        let users: Vec<usize> = self.history.iter().enumerate().filter(|(_, m)| m.role == Role::User).map(|(i, _)| i).collect();
        if users.is_empty() {
            bail!("nothing to rewind");
        }
        let k = n.clamp(1, users.len());
        let idx = users[users.len() - k];
        let removed: Vec<String> = self.node_ids[idx..].to_vec();
        let prompt = self.history[idx].content.clone();
        let mut restored = 0;
        if files {
            for (path, before) in self.store()?.checkpoints_for(&removed)? {
                match before {
                    Some(text) => std::fs::write(&path, text)?,
                    None => {
                        let _ = std::fs::remove_file(&path);
                    }
                }
                restored += 1;
            }
        }
        self.history.truncate(idx);
        self.node_ids.truncate(idx);
        self.store()?.set_head(&self.sid()?, self.node_ids.last().map(String::as_str))?;
        self.last_context = 0;
        let mut msg =
            format!("Rewound {k} turn{} ({} messages kept on a side branch, see /tree).", if k == 1 { "" } else { "s" }, removed.len());
        if files {
            msg.push_str(&format!(" Restored {restored} file change{}.", if restored == 1 { "" } else { "s" }));
        }
        let short: String = prompt.chars().take(80).collect();
        msg.push_str(&format!(" Rewound prompt was: \"{short}\""));
        Ok(msg)
    }

    pub fn checkout(&mut self, target: &str) -> Result<String> {
        let sid = self.sid()?;
        let node = self.store()?.resolve_node(&sid, target)?;
        self.load_path(Some(&node))?;
        self.store()?.set_head(&sid, Some(&node))?;
        Ok(format!("Checked out {} ({} messages).", &node[..8.min(node.len())], self.history.len()))
    }

    pub fn name_branch(&mut self, name: &str) -> Result<()> {
        let head = self.node_ids.last().cloned().ok_or_else(|| anyhow!("conversation is empty"))?;
        self.store()?.set_branch(&self.sid()?, name, &head)
    }

    /// Estimated (used, window) tokens for the context meter.
    pub fn context_usage(&self) -> (u64, u64) {
        let window = self.cfg.resolve(None).map(|p| context_window(&p.model)).unwrap_or(131_072);
        if self.last_context > 0 {
            return (self.last_context, window);
        }
        let chars: usize =
            self.history.iter().map(|m| m.content.len() + m.tool_calls.iter().map(|t| t.arguments.len()).sum::<usize>()).sum::<usize>()
                + self.pinned.iter().filter_map(|p| p.metadata().ok()).map(|m| m.len() as usize).sum::<usize>()
                + 6000;
        ((chars / 4) as u64, window)
    }

    pub fn toggle_pin(&mut self, path: &Path) -> bool {
        if let Some(i) = self.pinned.iter().position(|p| p == path) {
            self.pinned.remove(i);
            false
        } else {
            self.pinned.push(path.to_path_buf());
            true
        }
    }

    // ---------- the loop ----------

    pub async fn run(&mut self, input: String, cancel: CancellationToken) {
        self.record(Message::user(input.clone()));
        emit(&self.bus, Event::User { text: input });
        if let Err(e) = self.run_inner(&cancel).await {
            if cancel.is_cancelled() {
                emit(&self.bus, Event::Log { msg: "Interrupted.".into() });
            } else {
                let mut msg = format!("{e:#}");
                let lower = msg.to_lowercase();
                if lower.contains("model_not_found")
                    || (lower.contains("model") && (lower.contains("does not exist") || lower.contains("not found")))
                {
                    msg.push_str("\n  → run /models to list what this provider offers, then /model <id>");
                }
                emit(&self.bus, Event::Error { msg });
            }
        }
        self.fix_dangling();
        emit(&self.bus, Event::Done);
    }

    async fn run_inner(&mut self, cancel: &CancellationToken) -> Result<()> {
        let p = self.cfg.resolve(None)?;
        let defs = tools::defs();
        let live = |a: &Self| (tools::shell::describe_cwd(&a.shell, &a.cwd), a.shell.running());
        let (shell_cwd, jobs) = live(self);
        let mut system =
            crate::prompt::system(&self.cwd, &p, &self.pinned, &self.active_skills, &crate::prompt::Live { shell_cwd, jobs: &jobs });
        let thinking = (self.cfg.thinking && p.kind == "anthropic").then_some(self.cfg.thinking_budget);

        for step in 1..=self.cfg.max_steps {
            let (used, window) = self.context_usage();
            if used > window / 100 * 85 && self.history.iter().filter(|m| m.role == Role::User).count() >= 3 {
                emit(&self.bus, Event::Log { msg: format!("Context is {}% full; compacting older messages…", used * 100 / window.max(1)) });
                match self.compact(cancel).await {
                    Ok(m) => {
                        emit(&self.bus, Event::Log { msg: m });
                        let (shell_cwd, jobs) = live(self);
                        system = crate::prompt::system(
                            &self.cwd,
                            &p,
                            &self.pinned,
                            &self.active_skills,
                            &crate::prompt::Live { shell_cwd, jobs: &jobs },
                        );
                    }
                    Err(e) => emit(&self.bus, Event::Log { msg: format!("compaction failed: {e:#}") }),
                }
            }
            emit(&self.bus, Event::Step { step, provider: p.name.clone(), model: p.model.clone() });
            let mut turn = Turn::default();
            {
                let bus = self.bus.clone();
                let cwd = self.cwd.clone();
                let req = Request { system: &system, messages: &self.history, tools: &defs, max_tokens: self.cfg.max_tokens, thinking };
                let mut on = |d: Delta| turn.on(d, &bus, &cwd);
                let fut = providers::stream(&self.client, &p, req, &mut on);
                tokio::select! {
                    r = fut => r?,
                    _ = cancel.cancelled() => return Err(anyhow!("interrupted")),
                }
            }
            for (is_think, t) in turn.think.flush() {
                turn.push_text(is_think, t, &self.bus);
            }
            self.usage.0 += turn.usage.0;
            self.usage.1 += turn.usage.1;
            if turn.usage.0 > 0 {
                self.last_context = turn.usage.0 + turn.usage.1;
            }
            emit(&self.bus, Event::Usage { input: turn.usage.0, output: turn.usage.1 });

            let calls: Vec<ToolCall> = turn
                .calls
                .into_iter()
                .filter(|c| !c.name.is_empty())
                .map(|c| ToolCall { id: c.id, name: c.name, arguments: c.args })
                .collect();
            let mut msg = Message::assistant(turn.text);
            msg.tool_calls = calls.clone();
            msg.reasoning = (!turn.reasoning.is_empty()).then_some(turn.reasoning);
            msg.thinking_blocks = turn.thinking_blocks;
            msg.provider = Some(p.name.clone());
            msg.model = Some(p.model.clone());
            self.record(msg);
            let assistant_node = self.node_ids.last().cloned().unwrap_or_default();

            if calls.is_empty() {
                return Ok(());
            }
            for call in &calls {
                if cancel.is_cancelled() {
                    return Err(anyhow!("interrupted"));
                }
                let out = self.exec(call, &assistant_node, cancel).await;
                self.record(Message::tool(&call.id, out));
            }
        }
        emit(&self.bus, Event::Log { msg: format!("Stopped after {} steps (max_steps).", self.cfg.max_steps) });
        Ok(())
    }

    async fn exec(&mut self, call: &ToolCall, node: &str, cancel: &CancellationToken) -> String {
        let fail = |bus: &Bus, out: String| {
            emit(bus, Event::ToolResult { id: call.id.clone(), name: call.name.clone(), ok: false, output: out.clone() });
            out
        };
        let args: Value = if call.arguments.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str(&call.arguments) {
                Ok(v) => v,
                Err(e) => return fail(&self.bus, format!("Error: invalid JSON arguments ({e}). Send valid JSON.")),
            }
        };
        emit(
            &self.bus,
            Event::ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                summary: tools::summarize(&call.name, &args),
                args: args.clone(),
            },
        );

        let defs = tools::defs();
        let Some(def) = defs.iter().find(|d| d.name == call.name) else {
            return fail(&self.bus, format!("Error: unknown tool \"{}\"", call.name));
        };
        if call.name == "todo_write" {
            return match serde_json::from_value::<Vec<crate::events::TodoItem>>(args.get("todos").cloned().unwrap_or(json!([]))) {
                Ok(items) => {
                    let done = items.iter().filter(|t| t.status == "completed").count();
                    let next = items
                        .iter()
                        .find(|t| t.status == "in_progress")
                        .or_else(|| items.iter().find(|t| t.status == "pending"))
                        .map(|t| t.content.clone());
                    self.todos = items.clone();
                    emit(&self.bus, Event::Todos { items });
                    let out = match next {
                        Some(t) => format!("Todo list updated ({done}/{} done). Continue with: {t}", self.todos.len()),
                        None => format!("Todo list updated: all {} items done.", self.todos.len()),
                    };
                    emit(&self.bus, Event::ToolResult { id: call.id.clone(), name: call.name.clone(), ok: true, output: out.clone() });
                    out
                }
                Err(e) => fail(&self.bus, format!("Error: todos must be a list of {{content, status}}: {e}")),
            };
        }
        let danger =
            if call.name == "run_shell" { args.get("command").and_then(Value::as_str).and_then(tools::shell::danger) } else { None };
        let file_change = matches!(call.name.as_str(), "write_file" | "edit_file");
        let mut partial: Option<(PathBuf, String, usize, usize)> = None; // (path, merged, accepted, total)
        if def.needs_approval && (danger.is_some() || (!self.cfg.auto_approve && !self.always.contains(&call.name))) {
            let (summary, detail, hunks) = tools::approval_text(&call.name, &args, &self.cwd);
            let rx = self.approvals.register(&call.id);
            emit(&self.bus, Event::ApprovalRequest { id: call.id.clone(), tool: call.name.clone(), summary, detail, hunks });
            let ans = tokio::select! {
                a = rx => a.unwrap_or(Answer { decision: Decision::Deny, hunks: None }),
                _ = cancel.cancelled() => Answer { decision: Decision::Deny, hunks: None },
            };
            emit(&self.bus, Event::ApprovalResolved { id: call.id.clone(), decision: ans.decision });
            match ans.decision {
                Decision::Deny => {
                    return fail(
                        &self.bus,
                        "The user denied this action. Do not retry it; ask how to proceed or try a different approach.".into(),
                    );
                }
                Decision::Always if danger.is_none() => {
                    self.always.insert(call.name.clone());
                }
                Decision::Always => {}
                Decision::Allow => {}
            }
            if let (true, Some(sel)) = (file_change, ans.hunks) {
                let accepted = sel.iter().filter(|b| **b).count();
                if accepted == 0 {
                    return fail(&self.bus, "The user rejected every hunk of this change. Ask what they want instead.".into());
                }
                if accepted < sel.len()
                    && let Ok((path, before, after)) = tools::propose(&self.cwd, &call.name, &args)
                {
                    let plan = diff::Plan::new(before.as_deref().unwrap_or(""), &after);
                    partial = Some((path, plan.apply(&sel), accepted, sel.len()));
                }
            }
        }
        let mut snapshot: Option<(PathBuf, Option<String>)> = None;
        if file_change && let Some(p) = args.get("path").and_then(Value::as_str) {
            let abs = tools::resolve(&self.cwd, p);
            let before = std::fs::read_to_string(&abs).ok();
            snapshot = Some((abs, before));
        }
        let r = if let Some((path, merged, accepted, total)) = &partial {
            std::fs::write(path, merged).map_err(anyhow::Error::from).map(|_| {
                format!(
                    "The user applied only {accepted} of {total} hunks of your change to {}. The rejected hunks were NOT applied. The file now contains the user's selection; read it before editing it again.",
                    tools::rel(&self.cwd, path)
                )
            })
        } else {
            let ctx = Ctx { cwd: &self.cwd, bus: &self.bus, call_id: &call.id, cancel, client: &self.client, shell: &self.shell };
            tokio::select! {
                r = tools::run(&call.name, &args, &ctx) => r,
                _ = cancel.cancelled() => Err(anyhow!("interrupted")),
            }
        };
        match r {
            Ok(out) => {
                if let Some((abs, before)) = snapshot {
                    let after = std::fs::read_to_string(&abs).ok();
                    if let Some(st) = &self.store {
                        let _ = st.add_checkpoint(node, &abs, before.as_deref(), after.as_deref());
                    }
                    let plan = diff::Plan::new(before.as_deref().unwrap_or(""), after.as_deref().unwrap_or(""));
                    let hunks = plan.views(2);
                    let added = hunks.iter().flat_map(|h| &h.lines).filter(|l| l.starts_with('+')).count();
                    let removed = hunks.iter().flat_map(|h| &h.lines).filter(|l| l.starts_with('-')).count();
                    emit(&self.bus, Event::FileDiff { id: call.id.clone(), path: tools::rel(&self.cwd, &abs), added, removed, hunks });
                    self.undo.push((abs, before));
                }
                emit(&self.bus, Event::ToolResult { id: call.id.clone(), name: call.name.clone(), ok: true, output: out.clone() });
                out
            }
            Err(e) => fail(&self.bus, format!("Error: {e:#}")),
        }
    }

    /// Summarizes everything before the last two user turns into one message. The original
    /// messages stay in the session tree (the compacted conversation is a new branch).
    pub async fn compact(&mut self, cancel: &CancellationToken) -> Result<String> {
        let users: Vec<usize> = self.history.iter().enumerate().filter(|(_, m)| m.role == Role::User).map(|(i, _)| i).collect();
        if users.len() < 3 {
            bail!("not enough history to compact yet (need at least 3 turns)");
        }
        let keep_from = users[users.len() - 2];
        let mut transcript = String::new();
        for m in &self.history[..keep_from] {
            match m.role {
                Role::User => transcript.push_str(&format!("\n## User\n{}\n", m.content)),
                Role::Assistant => {
                    if !m.content.is_empty() {
                        transcript.push_str(&format!("\n## Assistant\n{}\n", m.content));
                    }
                    for t in &m.tool_calls {
                        transcript.push_str(&format!("[tool call] {}({})\n", t.name, tools::truncate(&t.arguments, 600)));
                    }
                }
                Role::Tool => transcript.push_str(&format!("[tool result] {}\n", tools::truncate(&m.content, 1200))),
                Role::System => {}
            }
        }
        if transcript.len() > 150_000 {
            let mut cut = transcript.len() - 150_000;
            while !transcript.is_char_boundary(cut) {
                cut += 1;
            }
            transcript = transcript[cut..].to_string();
        }
        let p = self.cfg.resolve(None)?;
        let system = "You compress coding-agent conversations so the work can continue in a fresh context.";
        let ask = vec![Message::user(format!(
            "Summarize this conversation between a user and a coding agent so the agent can continue seamlessly. Include: the user's goals and preferences, decisions made, files created or changed (exact paths) and why, commands run and their outcomes, the current state, and open TODOs or unresolved errors. Be concise but don't drop details needed to continue.\n\n<conversation>{transcript}</conversation>"
        ))];
        let mut raw = String::new();
        {
            let mut on = |d: Delta| {
                if let Delta::Text(t) = d {
                    raw.push_str(&t);
                }
            };
            let req = Request { system, messages: &ask, tools: &[], max_tokens: 4000, thinking: None };
            tokio::select! {
                r = providers::stream(&self.client, &p, req, &mut on) => r?,
                _ = cancel.cancelled() => bail!("interrupted"),
            }
        }
        let mut f = ThinkFilter::default();
        let mut summary: String = f.feed(&raw).into_iter().chain(f.flush()).filter(|(t, _)| !t).map(|(_, s)| s).collect();
        summary = summary.trim().to_string();
        if summary.is_empty() {
            bail!("the model returned an empty summary");
        }
        let kept: Vec<Message> = self.history[keep_from..].to_vec();
        self.history.clear();
        self.node_ids.clear();
        self.record(Message::user(format!("[Summary of the earlier conversation, written when the context was compacted]\n\n{summary}")));
        self.record(Message::assistant("Understood. I'll continue from this summary."));
        for m in kept {
            self.record(m);
        }
        self.last_context = 0;
        Ok(format!("Compacted {keep_from} messages into a summary and kept the last 2 turns. The original messages are still in /tree."))
    }

    /// Every tool call must have a result, or providers reject the history.
    fn fix_dangling(&mut self) {
        let Some(pos) = self.history.iter().rposition(|m| m.role == Role::Assistant) else { return };
        let answered: HashSet<String> = self.history[pos + 1..].iter().filter_map(|m| m.tool_call_id.clone()).collect();
        let missing: Vec<String> = self.history[pos].tool_calls.iter().map(|c| c.id.clone()).filter(|id| !answered.contains(id)).collect();
        for id in missing {
            self.record(Message::tool(&id, "Interrupted by the user before this ran."));
        }
    }

    /// Restores the most recent file change. Returns a description.
    pub fn undo_last(&mut self) -> Result<String> {
        let Some((path, before)) = self.undo.pop() else { return Ok("Nothing to undo.".into()) };
        let shown = tools::rel(&self.cwd, &path);
        match before {
            Some(text) => {
                std::fs::write(&path, text)?;
                Ok(format!("Restored {shown}"))
            }
            None => {
                let _ = std::fs::remove_file(&path);
                Ok(format!("Removed {shown} (it was newly created)"))
            }
        }
    }
}
