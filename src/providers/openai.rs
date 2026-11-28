//! OpenAI-compatible chat completions: Groq, DeepSeek, Gemini, OpenRouter, Ollama, LM Studio,
//! OpenAI, Mistral, xAI, Together, Cerebras and any custom endpoint.

use super::{Delta, Request, post_json, sse_data};
use crate::config::Provider;
use crate::message::Role;
use anyhow::{Result, bail};
use serde_json::{Value, json};

pub fn build_body(p: &Provider, req: &Request<'_>) -> Value {
    let mut msgs = vec![json!({ "role": "system", "content": req.system })];
    let last_user = req.messages.iter().rposition(|m| m.role == Role::User);
    for (i, m) in req.messages.iter().enumerate() {
        match m.role {
            Role::System => msgs.push(json!({ "role": "system", "content": m.content })),
            Role::User => msgs.push(json!({ "role": "user", "content": m.content })),
            Role::Tool => msgs.push(json!({
                "role": "tool",
                "tool_call_id": m.tool_call_id,
                "content": if m.content.is_empty() { "(no output)" } else { &m.content },
            })),
            Role::Assistant => {
                let mut o = json!({ "role": "assistant" });
                if m.tool_calls.is_empty() {
                    o["content"] = json!(m.content);
                } else {
                    o["content"] = if m.content.is_empty() { Value::Null } else { json!(m.content) };
                    o["tool_calls"] = m
                        .tool_calls
                        .iter()
                        .map(|t| {
                            let args = if t.arguments.trim().is_empty() { "{}" } else { t.arguments.as_str() };
                            json!({ "id": t.id, "type": "function", "function": { "name": t.name, "arguments": args } })
                        })
                        .collect();
                }
                // DeepSeek thinking mode wants reasoning echoed back within the current turn only,
                // and only when it came from DeepSeek itself.
                let same_provider = m.provider.as_deref() == Some(p.name.as_str());
                if p.echo_reasoning
                    && same_provider
                    && last_user.is_some_and(|u| i > u)
                    && let Some(r) = &m.reasoning
                {
                    o["reasoning_content"] = json!(r);
                }
                msgs.push(o);
            }
        }
    }
    let mut body = json!({ "model": p.model, "messages": msgs, "stream": true });
    if !req.tools.is_empty() {
        body["tools"] = req
            .tools
            .iter()
            .map(
                |t| json!({ "type": "function", "function": { "name": t.name, "description": t.description, "parameters": t.parameters } }),
            )
            .collect();
    }
    if p.usage {
        body["stream_options"] = json!({ "include_usage": true });
    }
    body
}

pub async fn stream(client: &reqwest::Client, p: &Provider, req: Request<'_>, on: &mut (dyn FnMut(Delta) + Send)) -> Result<()> {
    let body = build_body(p, &req);
    let url = format!("{}/chat/completions", p.base_url.trim_end_matches('/'));
    let mut headers = vec![];
    if !p.api_key.is_empty() {
        headers.push(("authorization", format!("Bearer {}", p.api_key)));
    }
    if p.name == "openrouter" {
        headers.push(("x-title", "rustard".to_string()));
    }
    let resp = post_json(client, &url, &headers, &body).await?;
    sse_data(resp, |data| {
        if data == "[DONE]" {
            return Ok(false);
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else { return Ok(true) };
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            bail!("{} stream error: {err}", p.name);
        }
        let usage = v.get("usage").filter(|u| u.is_object()).or_else(|| v.pointer("/x_groq/usage"));
        if let Some(u) = usage {
            on(Delta::Usage { input: u["prompt_tokens"].as_u64().unwrap_or(0), output: u["completion_tokens"].as_u64().unwrap_or(0) });
        }
        let Some(ch) = v["choices"].get(0) else { return Ok(true) };
        let d = &ch["delta"];
        for key in ["reasoning_content", "reasoning"] {
            if let Some(s) = d[key].as_str().filter(|s| !s.is_empty()) {
                on(Delta::Thinking(s.to_string()));
                break;
            }
        }
        if let Some(s) = d["content"].as_str().filter(|s| !s.is_empty()) {
            on(Delta::Text(s.to_string()));
        }
        if let Some(tcs) = d["tool_calls"].as_array() {
            for tc in tcs {
                let args = match &tc["function"]["arguments"] {
                    Value::String(s) => s.clone(),
                    Value::Null => String::new(),
                    other => other.to_string(), // some servers send an object
                };
                on(Delta::Tool {
                    index: tc["index"].as_u64(),
                    id: tc["id"].as_str().filter(|s| !s.is_empty()).map(String::from),
                    name: tc["function"]["name"].as_str().filter(|s| !s.is_empty()).map(String::from),
                    args,
                });
            }
        }
        Ok(true)
    })
    .await
}
