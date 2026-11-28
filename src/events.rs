//! Everything the agent does becomes an `Event` on one broadcast bus. The REPL renders it
//! today; the TUI, dashboard and VS Code extension subscribe to the same stream later.

use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, oneshot};

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    User {
        text: String,
    },
    Step {
        step: u32,
        provider: String,
        model: String,
    },
    Text {
        delta: String,
    },
    Thinking {
        delta: String,
    },
    ToolStart {
        id: String,
        name: String,
    },
    /// Live code as the model types it. `old` is sent once for edits.
    CodeStream {
        id: String,
        tool: String,
        path: String,
        delta: String,
        old: Option<String>,
    },
    ToolCall {
        id: String,
        name: String,
        summary: String,
        args: serde_json::Value,
    },
    ToolOutput {
        id: String,
        chunk: String,
    },
    ToolResult {
        id: String,
        name: String,
        ok: bool,
        output: String,
    },
    /// The agent is blocked until a front-end answers. For file changes, `hunks` lets the user
    /// accept a subset of the change (see `Answer::hunks`).
    ApprovalRequest {
        id: String,
        tool: String,
        summary: String,
        detail: String,
        hunks: Vec<crate::diff::Hunk>,
    },
    ApprovalResolved {
        id: String,
        decision: Decision,
    },
    /// A file was changed; the diff of what was actually written.
    FileDiff {
        id: String,
        path: String,
        added: usize,
        removed: usize,
        hunks: Vec<crate::diff::Hunk>,
    },
    /// The agent's task checklist changed (todo_write).
    Todos {
        items: Vec<TodoItem>,
    },
    Usage {
        input: u64,
        output: u64,
    },
    Log {
        msg: String,
    },
    Error {
        msg: String,
    },
    Done,
}

#[derive(Clone, Debug, Serialize, serde::Deserialize, PartialEq)]
pub struct TodoItem {
    pub content: String,
    /// "pending", "in_progress" or "completed"
    pub status: String,
}

pub type Bus = broadcast::Sender<Event>;

pub fn new_bus() -> Bus {
    broadcast::channel(16384).0
}

pub fn emit(bus: &Bus, ev: Event) {
    let _ = bus.send(ev);
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Deny,
    Always,
}

/// A front-end's answer to an approval request. `hunks` (one bool per hunk) applies only part
/// of a file change; `None` means all-or-nothing according to `decision`.
#[derive(Clone, Debug)]
pub struct Answer {
    pub decision: Decision,
    pub hunks: Option<Vec<bool>>,
}

/// Pending approval requests. Any front-end (terminal, dashboard) may resolve them.
#[derive(Clone, Default)]
pub struct Approvals(Arc<Mutex<HashMap<String, oneshot::Sender<Answer>>>>);

impl Approvals {
    pub fn register(&self, id: &str) -> oneshot::Receiver<Answer> {
        let (tx, rx) = oneshot::channel();
        self.0.lock().unwrap().insert(id.to_string(), tx);
        rx
    }
    pub fn resolve(&self, id: &str, d: Decision) -> bool {
        self.answer(id, Answer { decision: d, hunks: None })
    }
    pub fn answer(&self, id: &str, a: Answer) -> bool {
        match self.0.lock().unwrap().remove(id) {
            Some(tx) => tx.send(a).is_ok(),
            None => false,
        }
    }
}
