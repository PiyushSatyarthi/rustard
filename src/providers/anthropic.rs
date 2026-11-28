//! Anthropic Messages API (Claude), including extended thinking.

use super::{Delta, Request, post_json, sse_data};
use crate::config::Provider;
use crate::message::{Message, Role};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn push(out: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last["role"] == role
    {
        last["content"].as_array_mut().unwrap().extend(blocks);
        return;
    }
    out.push(json!({ "role": role, "content": blocks }));
}

pub fn translate(messages: &[Message]) -> Vec<Value> {
    let mut out = vec![];
    for m in messages {
        match m.role {
            Role::System | Role::User => {
                let text = if m.content.is_empty() { "(empty)" } else { &m.content };
                push(&mut out, "user", vec![json!({ "type": "text", "text": text })]);
            }
            Role::Assistant => {
                let mut blocks = vec![];
                if m.provider.as_deref() == Some("anthropic") {
                    blocks.extend(m.thinking_blocks.iter().cloned());
                }
                if !m.content.is_empty() {
                    blocks.push(json!({ "type": "text", "text": m.content }));
                }
                for t in &m.tool_calls {
                    let input: Value = serde_json::from_str(&t.arguments).unwrap_or(json!({}));
                    let input = if input.is_object() { input } else { json!({}) };
                    blocks.push(json!({ "type": "tool_use", "id": t.id, "name": t.name, "input": input }));
                }
                if blocks.is_empty() {
                    blocks.push(json!({ "type": "text", "text": "(no response)" }));
                }
                push(&mut out, "assistant", blocks);
            }
            Role::Tool => {
                let content = if m.content.is_empty() { "(no output)" } else { &m.content };
                push(&mut out, "user", vec![json!({ "type": "tool_result", "tool_use_id": m.tool_call_id, "content": content })]);
            }
        }
    }
    out
}

pub async fn stream(client: &reqwest::Client, p: &Provider, req: Request<'_>, on: &mut (dyn FnMut(Delta) + Send)) -> Result<()> {
    let mut max_tokens = req.max_tokens;
    let mut body = json!({
        "model": p.model,
        "system": req.system,
        "messages": translate(req.messages),
        "stream": true,
    });
    if !req.tools.is_empty() {
        body["tools"] =
            req.tools.iter().map(|t| json!({ "name": t.name, "description": t.description, "input_schema": t.parameters })).collect();
    }
    if let Some(budget) = req.thinking {
        body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
        max_tokens = max_tokens.max(budget + 4096);
    }
    body["max_tokens"] = json!(max_tokens);

    let url = format!("{}/messages", p.base_url.trim_end_matches('/'));
    let headers = [("x-api-key", p.api_key.clone()), ("anthropic-version", "2023-06-01".to_string())];
    let resp = post_json(client, &url, &headers, &body).await?;

    // index -> (block json being assembled)
    let mut thinking: BTreeMap<u64, Value> = BTreeMap::new();
    let mut input_tokens = 0u64;
    sse_data(resp, |data| {
        let Ok(v) = serde_json::from_str::<Value>(data) else { return Ok(true) };
        let idx = v["index"].as_u64().unwrap_or(0);
        match v["type"].as_str().unwrap_or("") {
            "message_start" => {
                input_tokens = v["message"]["usage"]["input_tokens"].as_u64().unwrap_or(0);
                on(Delta::Usage { input: input_tokens, output: 0 });
            }
            "content_block_start" => {
                let cb = &v["content_block"];
                match cb["type"].as_str().unwrap_or("") {
                    "tool_use" => on(Delta::Tool {
                        index: Some(idx),
                        id: cb["id"].as_str().map(String::from),
                        name: cb["name"].as_str().map(String::from),
                        args: String::new(),
                    }),
                    "thinking" => {
                        thinking.insert(idx, json!({ "type": "thinking", "thinking": "", "signature": "" }));
                    }
                    "redacted_thinking" => {
                        thinking.insert(idx, cb.clone());
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let d = &v["delta"];
                match d["type"].as_str().unwrap_or("") {
                    "text_delta" => on(Delta::Text(d["text"].as_str().unwrap_or("").to_string())),
                    "thinking_delta" => {
                        let t = d["thinking"].as_str().unwrap_or("");
                        if let Some(b) = thinking.get_mut(&idx) {
                            let cur = b["thinking"].as_str().unwrap_or("").to_string();
                            b["thinking"] = json!(cur + t);
                        }
                        on(Delta::Thinking(t.to_string()));
                    }
                    "signature_delta" => {
                        if let Some(b) = thinking.get_mut(&idx) {
                            let cur = b["signature"].as_str().unwrap_or("").to_string();
                            b["signature"] = json!(cur + d["signature"].as_str().unwrap_or(""));
                        }
                    }
                    "input_json_delta" => on(Delta::Tool {
                        index: Some(idx),
                        id: None,
                        name: None,
                        args: d["partial_json"].as_str().unwrap_or("").to_string(),
                    }),
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(o) = v["usage"]["output_tokens"].as_u64() {
                    on(Delta::Usage { input: input_tokens, output: o });
                }
            }
            "error" => bail!("anthropic stream error: {}", v["error"]),
            "message_stop" => return Ok(false),
            _ => {}
        }
        Ok(true)
    })
    .await?;
    if !thinking.is_empty() {
        on(Delta::ThinkingBlocks(thinking.into_values().collect()));
    }
    Ok(())
}
