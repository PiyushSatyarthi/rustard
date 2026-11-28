use super::{Ctx, str_arg};
use crate::events::{Event, emit};
use anyhow::{Result, bail};
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

fn command(cmd: &str) -> Command {
    if cfg!(windows) {
        let mut c = Command::new("powershell.exe");
        let script = format!("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; $ProgressPreference = 'SilentlyContinue'; {cmd}");
        c.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        c
    } else {
        let mut c = Command::new("bash");
        c.args(["-lc", cmd]);
        c
    }
}

fn pump(r: impl AsyncRead + Unpin + Send + 'static, tx: mpsc::UnboundedSender<String>) {
    tokio::spawn(async move {
        let mut r = BufReader::new(r);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match r.read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf).trim_end_matches(['\r', '\n']).to_string();
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            }
        }
    });
}

pub async fn run(args: &Value, ctx: &Ctx<'_>) -> Result<String> {
    let cmd = str_arg(args, "command")?;
    let timeout = args.get("timeout_sec").and_then(Value::as_u64).unwrap_or(120).clamp(1, 600);
    let mut child =
        command(cmd).current_dir(ctx.cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).spawn()?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    pump(child.stdout.take().unwrap(), tx.clone());
    pump(child.stderr.take().unwrap(), tx);

    let mut output = String::new();
    let on_line = |line: String, output: &mut String| {
        emit(ctx.bus, Event::ToolOutput { id: ctx.call_id.to_string(), chunk: line.clone() });
        output.push_str(&line);
        output.push('\n');
    };
    let deadline = tokio::time::sleep(Duration::from_secs(timeout));
    tokio::pin!(deadline);
    let status = loop {
        tokio::select! {
            Some(line) = rx.recv() => on_line(line, &mut output),
            st = child.wait() => break Some(st?),
            _ = &mut deadline => {
                let _ = child.kill().await;
                break None;
            }
            _ = ctx.cancel.cancelled() => {
                let _ = child.kill().await;
                bail!("interrupted");
            }
        }
    };
    // Drain whatever is still buffered (bounded, in case a grandchild keeps the pipe open).
    let drain = async {
        while let Some(line) = rx.recv().await {
            on_line(line, &mut output);
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), drain).await;

    let head = match status {
        Some(s) => format!("exit code: {}", s.code().map_or("killed".to_string(), |c| c.to_string())),
        None => format!("timed out after {timeout}s (process killed)"),
    };
    Ok(if output.trim().is_empty() { format!("{head}\n(no output)") } else { format!("{head}\n{output}") })
}
