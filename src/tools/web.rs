use super::{Ctx, str_arg, truncate};
use anyhow::{Result, bail};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;
use std::time::Duration;

static SCRIPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<(script|style|noscript|svg)[^>]*>.*?</(script|style|noscript|svg)>").unwrap());
static BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)</?(p|div|br|li|h[1-6]|tr|section|article|pre)[^>]*>").unwrap());
static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]+>").unwrap());
static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]+").unwrap());
static LINES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n\s*\n+").unwrap());

pub fn html_to_text(html: &str) -> String {
    let s = SCRIPT.replace_all(html, "");
    let s = BLOCK.replace_all(&s, "\n");
    let s = TAG.replace_all(&s, "");
    let s = s
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    let s = SPACES.replace_all(&s, " ");
    LINES.replace_all(&s, "\n\n").trim().to_string()
}

pub async fn fetch(args: &Value, ctx: &Ctx<'_>) -> Result<String> {
    let url = str_arg(args, "url")?;
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        bail!("only http(s) URLs are supported");
    }
    let resp = ctx.client.get(url).timeout(Duration::from_secs(25)).send().await?;
    let status = resp.status();
    let is_html = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|ct| ct.contains("html"));
    let body = resp.text().await?;
    let text = if is_html { html_to_text(&body) } else { body };
    Ok(format!("HTTP {status}\n\n{}", truncate(&text, 20_000)))
}
