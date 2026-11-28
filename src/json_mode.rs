//! `rustard --json`: a headless, line-delimited JSON protocol so any UI (IDE app, VS Code
//! extension, web dashboard…) can drive the agent as a subprocess. See docs/UI_INTEGRATION.md.
//!
//! stdin  → one JSON request per line  ({"type":"prompt","text":"…"}, …)
//! stdout ← one JSON event per line    ({"type":"text","delta":"…"}, …)

use crate::events::{Decision, Event};
use crate::providers;
use crate::repl::{Shared, expand_mentions};
use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::BufRead;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Request {
    Prompt { text: String },
    Approve { id: String, decision: String, hunks: Option<Vec<bool>> },
    Cancel,
    Command { line: String },
    State,
    Providers,
    Models { provider: Option<String> },
    SetModel { provider: Option<String>, model: String },
    Quit,
}

fn send(v: &Value) {
    println!("{v}");
}

fn state(a: &crate::agent::Agent) -> Value {
    let p = a.cfg.resolve(None).ok();
    let (used, window) = a.context_usage();
    json!({
        "type": "state",
        "provider": p.as_ref().map(|p| p.name.clone()),
        "model": p.as_ref().map(|p| p.model.clone()),
        "has_key": p.as_ref().map(|p| !p.api_key.is_empty() || p.key_env.is_none()),
        "session_id": a.session_id,
        "title": a.title,
        "messages": a.history.len(),
        "context": { "used": used, "window": window },
        "pinned": a.pinned.iter().map(|p| crate::tools::rel(&a.cwd, p)).collect::<Vec<_>>(),
        "auto_approve": a.cfg.auto_approve,
        "cwd": a.cwd.to_string_lossy(),
    })
}

pub fn run(s: Shared) -> Result<()> {
    let busy = Arc::new(AtomicBool::new(false));
    let cancel: Arc<std::sync::Mutex<Option<CancellationToken>>> = Default::default();

    // Event writer: forwards every bus event to stdout as one JSON line.
    let mut rx = s.bus.subscribe();
    let b = busy.clone();
    std::thread::spawn(move || {
        loop {
            match rx.blocking_recv() {
                Ok(ev) => {
                    if matches!(ev, Event::Done) {
                        b.store(false, Ordering::SeqCst);
                    }
                    if let Ok(v) = serde_json::to_value(&ev) {
                        send(&v);
                    }
                }
                Err(RecvError::Lagged(n)) => send(&json!({ "type": "error", "msg": format!("ui fell behind; {n} events dropped") })),
                Err(RecvError::Closed) => break,
            }
        }
    });

    {
        let a = s.rt.block_on(s.agent.lock());
        let mut ready = state(&a);
        ready["type"] = json!("ready");
        ready["version"] = json!(env!("CARGO_PKG_VERSION"));
        ready["protocol"] = json!(PROTOCOL_VERSION);
        send(&ready);
    }

    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                send(&json!({ "type": "error", "msg": format!("bad request: {e}") }));
                continue;
            }
        };
        match req {
            Request::Prompt { text } => {
                if busy.swap(true, Ordering::SeqCst) {
                    send(&json!({ "type": "error", "msg": "agent is busy; send {\"type\":\"cancel\"} first" }));
                    continue;
                }
                let token = CancellationToken::new();
                *cancel.lock().unwrap() = Some(token.clone());
                let agent = s.agent.clone();
                let full = expand_mentions(&text, &s.cwd);
                s.rt.spawn(async move { agent.lock().await.run(full, token).await });
            }
            Request::Approve { id, decision, hunks } => {
                let d = match decision.as_str() {
                    "allow" | "yes" | "y" => Decision::Allow,
                    "always" => Decision::Always,
                    _ => Decision::Deny,
                };
                if !s.approvals.answer(&id, crate::events::Answer { decision: d, hunks }) {
                    send(&json!({ "type": "error", "msg": format!("no pending approval with id {id}") }));
                }
            }
            Request::Cancel => {
                if let Some(t) = cancel.lock().unwrap().as_ref() {
                    t.cancel();
                }
            }
            Request::Quit => break,
            other => {
                // Everything else needs the agent idle.
                let Ok(mut a) = s.agent.try_lock() else {
                    send(&json!({ "type": "error", "msg": "agent is busy" }));
                    continue;
                };
                let reply = match other {
                    Request::State => state(&a),
                    Request::Command { line } => match s.rt.block_on(crate::commands::run(&line, &mut a)) {
                        Ok(o) => {
                            json!({ "type": "command_result", "lines": o.lines, "refill": o.refill, "submit": o.submit, "quit": o.quit })
                        }
                        Err(e) => json!({ "type": "command_result", "error": format!("{e:#}") }),
                    },
                    Request::Providers => {
                        let list: Vec<Value> = a
                            .cfg
                            .all_providers()
                            .into_iter()
                            .map(|(name, p)| {
                                let r = a.cfg.resolve(Some(&name)).ok();
                                json!({
                                    "name": name,
                                    "kind": p.kind,
                                    "model": r.as_ref().map(|r| r.model.clone()),
                                    "has_key": p.key_env.is_none() || r.is_some_and(|r| !r.api_key.is_empty()),
                                    "current": name == a.cfg.provider,
                                })
                            })
                            .collect();
                        json!({ "type": "providers", "providers": list })
                    }
                    Request::Models { provider } => match a.cfg.resolve(provider.as_deref()) {
                        Ok(p) => match s.rt.block_on(providers::list_models(&a.client, &p)) {
                            Ok(ids) => json!({ "type": "models", "provider": p.name, "current": p.model, "models": ids }),
                            Err(e) => json!({ "type": "models", "provider": p.name, "error": format!("{e:#}") }),
                        },
                        Err(e) => json!({ "type": "models", "error": format!("{e:#}") }),
                    },
                    Request::SetModel { provider, model } => {
                        let prov = provider.unwrap_or_else(|| a.cfg.provider.clone());
                        match a.cfg.resolve(Some(&prov)) {
                            Ok(_) => {
                                a.cfg.provider = prov.clone();
                                a.cfg.models.insert(prov, model);
                                let _ = a.cfg.save();
                                a.last_context = 0;
                                state(&a)
                            }
                            Err(e) => json!({ "type": "error", "msg": format!("{e:#}") }),
                        }
                    }
                    _ => unreachable!(),
                };
                send(&reply);
                if reply["quit"] == json!(true) {
                    break;
                }
            }
        }
    }
    if let Some(t) = cancel.lock().unwrap().as_ref() {
        t.cancel();
    }
    Ok(())
}
