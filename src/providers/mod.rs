pub mod anthropic;
pub mod openai;

use crate::config::Provider;
use crate::message::Message;
use crate::tools::ToolDef;
use anyhow::{Result, bail};
use futures_util::StreamExt;
use std::time::Duration;

/// Normalized streaming deltas, identical for every provider.
#[derive(Debug, Clone)]
pub enum Delta {
    Text(String),
    Thinking(String),
    Tool { index: Option<u64>, id: Option<String>, name: Option<String>, args: String },
    ThinkingBlocks(Vec<serde_json::Value>),
    Usage { input: u64, output: u64 },
}

pub struct Request<'a> {
    pub system: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [ToolDef],
    pub max_tokens: u32,
    /// Anthropic extended thinking budget.
    pub thinking: Option<u32>,
}

pub async fn stream(client: &reqwest::Client, p: &Provider, req: Request<'_>, on: &mut (dyn FnMut(Delta) + Send)) -> Result<()> {
    if p.api_key.is_empty() && p.key_env.is_some() {
        bail!("no API key for {0}. Set {1} or run: /key {0} <your-key>", p.name, p.key_env.as_deref().unwrap_or(""));
    }
    match p.kind.as_str() {
        "anthropic" => anthropic::stream(client, p, req, on).await,
        _ => openai::stream(client, p, req, on).await,
    }
}

pub async fn list_models(client: &reqwest::Client, p: &Provider) -> Result<Vec<String>> {
    let url = format!("{}/models", p.base_url.trim_end_matches('/'));
    let mut rb = client.get(url);
    rb = match p.kind.as_str() {
        "anthropic" => rb.header("x-api-key", &p.api_key).header("anthropic-version", "2023-06-01"),
        _ if !p.api_key.is_empty() => rb.bearer_auth(&p.api_key),
        _ => rb,
    };
    let resp = rb.send().await?;
    if !resp.status().is_success() {
        bail!("HTTP {}: {}", resp.status(), resp.text().await.unwrap_or_default());
    }
    let v: serde_json::Value = resp.json().await?;
    let mut ids: Vec<String> = v["data"]
        .as_array()
        .or_else(|| v["models"].as_array())
        .map(|a| a.iter().filter_map(|m| m["id"].as_str().or(m["name"].as_str()).map(String::from)).collect())
        .unwrap_or_default();
    ids.sort();
    Ok(ids)
}

/// POST JSON with retries on 429 / 5xx / connection errors (respects `retry-after`).
pub async fn post_json(
    client: &reqwest::Client,
    url: &str,
    headers: &[(&str, String)],
    body: &serde_json::Value,
) -> Result<reqwest::Response> {
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let mut rb = client.post(url).json(body);
        for (k, v) in headers {
            rb = rb.header(*k, v);
        }
        match rb.send().await {
            Ok(resp) if resp.status().is_success() => return Ok(resp),
            Ok(resp) => {
                let status = resp.status();
                let retryable = status.as_u16() == 429 || status.is_server_error();
                if retryable && attempt < 4 {
                    let wait = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<f64>().ok())
                        .map(|s| s.clamp(0.5, 30.0))
                        .unwrap_or(2f64.powi(attempt as i32));
                    tokio::time::sleep(Duration::from_secs_f64(wait)).await;
                    continue;
                }
                let text = resp.text().await.unwrap_or_default();
                bail!("{status}: {}", text.chars().take(1500).collect::<String>());
            }
            Err(e) if attempt < 3 && (e.is_connect() || e.is_timeout()) => {
                tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
            }
            Err(e) => bail!("request failed: {e}"),
        }
    }
}

/// Reads an SSE response, calling `f` with each `data:` payload. `f` returns false to stop.
pub async fn sse_data(resp: reqwest::Response, mut f: impl FnMut(&str) -> Result<bool>) -> Result<()> {
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        buf.extend_from_slice(&chunk?);
        while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=nl).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\n', '\r']);
            if let Some(data) = line.strip_prefix("data:")
                && !f(data.trim_start())?
            {
                return Ok(());
            }
        }
    }
    Ok(())
}
