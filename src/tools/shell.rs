//! The agent's hands on the command line.
//!
//! - Foreground commands run in the configured shell; the working directory persists between
//!   calls (`cd` works), stdin is closed so nothing can hang waiting for input, pagers and
//!   colours are disabled, and output streams live.
//! - Background processes (dev servers, watchers, long builds) keep running across turns; the
//!   agent reads their output, writes to their stdin, and kills them (whole process tree).

use super::{Ctx, str_arg};
use crate::env::{ShellKind, shell};
use crate::events::{Event, emit};
use anyhow::{Result, anyhow, bail};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};

const CWD_MARKER: &str = "__RUSTARD_CWD__=";
const BG_BUFFER: usize = 2_000_000;

static ANSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[()][A-Za-z0-9]|\x1b[=>]").unwrap());

/// Removes colour codes and collapses carriage-return progress bars to their final state.
pub fn clean_line(raw: &str) -> String {
    let s = ANSI.replace_all(raw, "");
    let s = s.trim_end_matches(['\r', '\n']);
    match s.rsplit('\r').find(|seg| !seg.trim().is_empty()) {
        Some(seg) => seg.to_string(),
        None => String::new(),
    }
}

/// Keeps the start and (more importantly) the end of long output, where errors usually are.
pub fn head_tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let head_len = max / 4;
    let tail_len = max - head_len;
    let mut h = head_len;
    while !s.is_char_boundary(h) {
        h -= 1;
    }
    let mut t = s.len() - tail_len;
    while !s.is_char_boundary(t) {
        t += 1;
    }
    let omitted = s[h..t].lines().count();
    format!("{}\n… [{omitted} lines omitted] …\n{}", &s[..h], &s[t..])
}

fn base_command(program: &str) -> Command {
    let mut c = Command::new(program);
    // Non-interactive, no pagers, no colour codes.
    for (k, v) in [
        ("PAGER", "cat"),
        ("GIT_PAGER", "cat"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GCM_INTERACTIVE", "never"),
        ("NO_COLOR", "1"),
        ("FORCE_COLOR", "0"),
        ("CLICOLOR", "0"),
        ("PYTHONUNBUFFERED", "1"),
        ("PYTHONIOENCODING", "utf-8"),
        ("npm_config_fund", "false"),
        ("npm_config_update_notifier", "false"),
        ("DEBIAN_FRONTEND", "noninteractive"),
        ("RUSTARD", "1"),
    ] {
        c.env(k, v);
    }
    c
}

/// Builds the shell invocation. With `track_cwd`, a marker with the final working directory
/// is printed after the command so `cd` persists to the next call.
fn shell_command(kind: ShellKind, cmd: &str, track_cwd: bool) -> Command {
    match kind {
        ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
            let mut script = String::from(
                "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; $OutputEncoding = [System.Text.Encoding]::UTF8; \
                 $ProgressPreference = 'SilentlyContinue'; $global:LASTEXITCODE = 0\n",
            );
            script.push_str(cmd);
            if track_cwd {
                script.push_str(
                    "\n$__ok = $?; $__rc = $global:LASTEXITCODE\n\
                     [Console]::Out.WriteLine('');[Console]::Out.WriteLine('__RUSTARD_CWD__=' + (Get-Location).ProviderPath)\n\
                     if ($__rc -ne 0) { exit $__rc } elseif (-not $__ok) { exit 1 } else { exit 0 }",
                );
            }
            let mut c = base_command(kind.program());
            c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &script]);
            c
        }
        ShellKind::Bash | ShellKind::Sh => {
            let mut script = cmd.to_string();
            if track_cwd {
                script.push_str("\n__rc=$?\nprintf '\\n__RUSTARD_CWD__=%s\\n' \"$PWD\"\nexit $__rc");
            }
            let mut c = base_command(kind.program());
            c.args(["-c", &script]);
            c
        }
    }
}

/// Kills a process and all of its children.
pub fn kill_tree(pid: u32) {
    if cfg!(windows) {
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    } else {
        // Background processes are started in their own process group.
        let _ = std::process::Command::new("kill").args(["-TERM", &format!("-{pid}")]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        let _ = std::process::Command::new("kill").args(["-TERM", &pid.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).status();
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
                    if tx.send(String::from_utf8_lossy(&buf).into_owned()).is_err() {
                        break;
                    }
                }
            }
        }
    });
}

#[derive(Default)]
struct BgOutput {
    text: String,
    dropped: usize,
}

type ExitSlot = Arc<Mutex<Option<Option<i32>>>>;

struct Bg {
    command: String,
    cwd: PathBuf,
    pid: Option<u32>,
    started: Instant,
    output: Arc<Mutex<BgOutput>>,
    read_upto: usize,
    exit: ExitSlot,
    stdin: Option<Arc<tokio::sync::Mutex<ChildStdin>>>,
    kill: Option<oneshot::Sender<()>>,
}

/// Shell state that outlives a single tool call: the working directory and background jobs.
pub struct ShellManager {
    cwd: Mutex<PathBuf>,
    jobs: Mutex<BTreeMap<u32, Bg>>,
    next: AtomicU32,
}

impl ShellManager {
    pub fn new(cwd: PathBuf) -> Self {
        Self { cwd: Mutex::new(cwd), jobs: Mutex::new(BTreeMap::new()), next: AtomicU32::new(1) }
    }

    pub fn cwd(&self) -> PathBuf {
        self.cwd.lock().unwrap().clone()
    }

    pub fn running(&self) -> Vec<(u32, String)> {
        self.jobs.lock().unwrap().iter().filter(|(_, b)| b.exit.lock().unwrap().is_none()).map(|(id, b)| (*id, b.command.clone())).collect()
    }

    pub fn kill_all(&self) {
        let mut jobs = self.jobs.lock().unwrap();
        for b in jobs.values_mut() {
            if b.exit.lock().unwrap().is_none() {
                if let Some(pid) = b.pid {
                    kill_tree(pid);
                }
                if let Some(k) = b.kill.take() {
                    let _ = k.send(());
                }
            }
        }
    }
}

impl Drop for ShellManager {
    fn drop(&mut self) {
        self.kill_all();
    }
}

fn resolve_workdir(ctx: &Ctx<'_>, args: &Value) -> Result<PathBuf> {
    let base = ctx.shell.cwd();
    let dir = match args.get("workdir").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        Some(w) => super::resolve(&base, w),
        None => base,
    };
    if !dir.is_dir() {
        bail!("working directory {} does not exist", dir.display());
    }
    Ok(dir)
}

pub async fn run(args: &Value, ctx: &Ctx<'_>) -> Result<String> {
    let cmd = str_arg(args, "command")?;
    if args.get("background").and_then(Value::as_bool).unwrap_or(false) {
        return start_background(cmd, args, ctx);
    }
    let timeout = args.get("timeout_sec").and_then(Value::as_u64).unwrap_or(120).clamp(1, 1800);
    let dir = resolve_workdir(ctx, args)?;
    let kind = shell();
    let mut command = shell_command(kind, cmd, true);
    command.current_dir(&dir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|e| anyhow!("failed to start {}: {e}", kind.program()))?;
    let pid = child.id();
    let (tx, mut rx) = mpsc::unbounded_channel();
    pump(child.stdout.take().unwrap(), tx.clone());
    pump(child.stderr.take().unwrap(), tx);

    let mut output = String::new();
    let mut new_cwd: Option<PathBuf> = None;
    let mut on_line = |raw: String, output: &mut String| {
        let line = clean_line(&raw);
        if let Some(p) = line.strip_prefix(CWD_MARKER) {
            new_cwd = Some(PathBuf::from(p.trim()));
            return;
        }
        emit(ctx.bus, Event::ToolOutput { id: ctx.call_id.to_string(), chunk: line.clone() });
        if output.len() < 4_000_000 {
            output.push_str(&line);
            output.push('\n');
        }
    };
    let deadline = tokio::time::sleep(Duration::from_secs(timeout));
    tokio::pin!(deadline);
    let started = Instant::now();
    let status = loop {
        tokio::select! {
            Some(line) = rx.recv() => on_line(line, &mut output),
            st = child.wait() => break Some(st?),
            _ = &mut deadline => {
                if let Some(pid) = pid { kill_tree(pid); }
                let _ = child.kill().await;
                break None;
            }
            _ = ctx.cancel.cancelled() => {
                if let Some(pid) = pid { kill_tree(pid); }
                let _ = child.kill().await;
                bail!("interrupted");
            }
        }
    };
    let drain = async {
        while let Some(line) = rx.recv().await {
            on_line(line, &mut output);
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), drain).await;

    let mut notes = vec![];
    if let Some(c) = new_cwd.filter(|c| c.is_dir()) {
        let mut cur = ctx.shell.cwd.lock().unwrap();
        if *cur != c {
            notes.push(format!("(working directory is now {})", c.display()));
            *cur = c;
        }
    }
    let output = output.trim_end().to_string();
    let head = match status {
        Some(s) => format!("exit code: {}", s.code().map_or("killed".to_string(), |c| c.to_string())),
        None => format!(
            "timed out after {timeout}s; the process tree was killed. If it's a server, watcher or something waiting for input, \
             run it with background=true and use shell_output / shell_input instead."
        ),
    };
    let secs = started.elapsed().as_secs_f32();
    let timing = if secs >= 2.0 { format!(" ({secs:.1}s)") } else { String::new() };
    let body = if output.is_empty() { "(no output)".to_string() } else { head_tail(&output, 28_000) };
    let mut out = format!("{head}{timing}\n{body}");
    for n in notes {
        out.push('\n');
        out.push_str(&n);
    }
    Ok(out)
}

fn start_background(cmd: &str, args: &Value, ctx: &Ctx<'_>) -> Result<String> {
    let dir = resolve_workdir(ctx, args)?;
    let kind = shell();
    let mut command = shell_command(kind, cmd, false);
    command.current_dir(&dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|e| anyhow!("failed to start {}: {e}", kind.program()))?;
    let pid = child.id();
    let id = ctx.shell.next.fetch_add(1, Ordering::Relaxed);
    let output = Arc::new(Mutex::new(BgOutput::default()));
    let exit: ExitSlot = Arc::new(Mutex::new(None));
    let stdin = child.stdin.take().map(|s| Arc::new(tokio::sync::Mutex::new(s)));
    let (tx, mut rx) = mpsc::unbounded_channel();
    pump(child.stdout.take().unwrap(), tx.clone());
    pump(child.stderr.take().unwrap(), tx);

    let out = output.clone();
    tokio::spawn(async move {
        while let Some(raw) = rx.recv().await {
            let line = clean_line(&raw);
            let mut o = out.lock().unwrap();
            o.text.push_str(&line);
            o.text.push('\n');
            if o.text.len() > BG_BUFFER {
                let mut c = o.text.len() - BG_BUFFER / 2;
                while !o.text.is_char_boundary(c) {
                    c += 1;
                }
                o.text.drain(..c);
                o.dropped += c;
            }
        }
    });
    let (kill_tx, kill_rx) = oneshot::channel::<()>();
    let ex = exit.clone();
    tokio::spawn(async move {
        tokio::select! {
            st = child.wait() => {
                *ex.lock().unwrap() = Some(st.ok().and_then(|s| s.code()));
            }
            _ = kill_rx => {
                let _ = child.kill().await;
                *ex.lock().unwrap() = Some(None);
            }
        }
    });
    ctx.shell.jobs.lock().unwrap().insert(
        id,
        Bg {
            command: cmd.to_string(),
            cwd: dir.clone(),
            pid,
            started: Instant::now(),
            output,
            read_upto: 0,
            exit,
            stdin,
            kill: Some(kill_tx),
        },
    );
    Ok(format!(
        "Started background job {id} (pid {}) in {}.\nRead its output with shell_output(id={id}), send input with shell_input, stop it with shell_kill.",
        pid.map_or("?".into(), |p| p.to_string()),
        dir.display()
    ))
}

fn job_id(args: &Value) -> Result<u32> {
    args.get("id").and_then(Value::as_u64).map(|v| v as u32).ok_or_else(|| anyhow!("missing job \"id\" (see shell_list)"))
}

pub async fn output(args: &Value, ctx: &Ctx<'_>) -> Result<String> {
    let id = job_id(args)?;
    let wait = args.get("wait_sec").and_then(Value::as_u64).unwrap_or(0).min(120);
    let filter = args.get("filter").and_then(Value::as_str).filter(|f| !f.is_empty()).map(Regex::new).transpose()?;
    let deadline = Instant::now() + Duration::from_secs(wait);
    loop {
        let (has_new, done) = {
            let jobs = ctx.shell.jobs.lock().unwrap();
            let b = jobs.get(&id).ok_or_else(|| anyhow!("no background job {id}"))?;
            let o = b.output.lock().unwrap();
            (o.text.len() + o.dropped > b.read_upto, b.exit.lock().unwrap().is_some())
        };
        if done || (has_new && wait == 0) || Instant::now() >= deadline || ctx.cancel.is_cancelled() {
            break;
        }
        if has_new {
            // give the process a moment to finish its burst of output
            tokio::time::sleep(Duration::from_millis(300)).await;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let mut jobs = ctx.shell.jobs.lock().unwrap();
    let b = jobs.get_mut(&id).ok_or_else(|| anyhow!("no background job {id}"))?;
    let o = b.output.lock().unwrap();
    let total = o.text.len() + o.dropped;
    let mut s = b.read_upto.saturating_sub(o.dropped).min(o.text.len());
    while !o.text.is_char_boundary(s) {
        s += 1;
    }
    let mut new = o.text[s..].to_string();
    drop(o);
    b.read_upto = total;
    if let Some(f) = &filter {
        new = new.lines().filter(|l| f.is_match(l)).collect::<Vec<_>>().join("\n");
    }
    let status = match *b.exit.lock().unwrap() {
        None => format!("running for {}s", b.started.elapsed().as_secs()),
        Some(Some(c)) => format!("exited with code {c}"),
        Some(None) => "killed".to_string(),
    };
    let body = if new.trim().is_empty() { "(no new output)".to_string() } else { head_tail(new.trim_end(), 24_000) };
    Ok(format!("job {id} [{status}] {}\n{body}", b.command))
}

pub async fn input(args: &Value, ctx: &Ctx<'_>) -> Result<String> {
    let id = job_id(args)?;
    let text = str_arg(args, "text")?;
    let newline = args.get("newline").and_then(Value::as_bool).unwrap_or(true);
    let stdin = {
        let jobs = ctx.shell.jobs.lock().unwrap();
        let b = jobs.get(&id).ok_or_else(|| anyhow!("no background job {id}"))?;
        if b.exit.lock().unwrap().is_some() {
            bail!("job {id} has already exited");
        }
        b.stdin.clone().ok_or_else(|| anyhow!("job {id} has no stdin"))?
    };
    let mut data = text.to_string();
    if newline {
        data.push('\n');
    }
    let mut w = stdin.lock().await;
    w.write_all(data.as_bytes()).await?;
    w.flush().await?;
    Ok(format!("Sent {} bytes to job {id}. Read the reaction with shell_output(id={id}, wait_sec=2).", data.len()))
}

pub fn kill(args: &Value, ctx: &Ctx<'_>) -> Result<String> {
    let id = job_id(args)?;
    let mut jobs = ctx.shell.jobs.lock().unwrap();
    let b = jobs.get_mut(&id).ok_or_else(|| anyhow!("no background job {id}"))?;
    if b.exit.lock().unwrap().is_some() {
        return Ok(format!("job {id} had already exited"));
    }
    if let Some(pid) = b.pid {
        kill_tree(pid);
    }
    if let Some(k) = b.kill.take() {
        let _ = k.send(());
    }
    Ok(format!("Killed job {id} ({}) and its child processes.", b.command))
}

pub fn list(ctx: &Ctx<'_>) -> Result<String> {
    let jobs = ctx.shell.jobs.lock().unwrap();
    let mut out = vec![format!("shell: {} · working directory: {}", shell().label(), ctx.shell.cwd().display())];
    if jobs.is_empty() {
        out.push("no background jobs".into());
    }
    for (id, b) in jobs.iter() {
        let status = match *b.exit.lock().unwrap() {
            None => format!("running {}s", b.started.elapsed().as_secs()),
            Some(Some(c)) => format!("exited {c}"),
            Some(None) => "killed".into(),
        };
        out.push(format!("job {id}: [{status}] {} (in {})", b.command, b.cwd.display()));
    }
    Ok(out.join("\n"))
}

/// Commands that must always be confirmed, even with auto-approve or "always" on.
pub fn danger(cmd: &str) -> Option<&'static str> {
    static RULES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
        [
            (
                r"(?i)\brm\s+(-[a-z]*\s+)*-[a-z]*(rf|fr)[a-z]*\s+(/|~|\*|\.|\$home|/\*)(\s|$)",
                "recursive delete of a root, home or current directory",
            ),
            (
                r#"(?i)\bremove-item\b[^;|]*-recurse[^;|]*\s(['"]?[a-z]:\\?['"]?|~|\\|/|\.|\*)(\s|$)"#,
                "recursive delete of a drive, home or current directory",
            ),
            (r"(?i)\b(rd|rmdir)\s+/s\b", "recursive directory delete"),
            (r"(?i)\bdel\s+/[sq]", "recursive file delete"),
            (r"(?i)\bformat(\.com)?\s+[a-z]:", "formats a drive"),
            (r"(?i)\b(diskpart|mkfs(\.\w+)?|fdisk|parted)\b", "disk partitioning or formatting"),
            (r"(?i)\bdd\s+[^|;]*of=/dev/", "raw write to a device"),
            (r"(?i)\bgit\s+push\b[^;|&]*(--force|\s-f\b|--force-with-lease)", "force push"),
            (r"(?i)\bgit\s+reset\s+--hard", "discards uncommitted work"),
            (r"(?i)\bgit\s+clean\s+-[a-z]*f", "deletes untracked files"),
            (r"(?i)\bgit\s+(checkout|restore)\s+(--\s+)?\.(\s|$)", "discards uncommitted changes"),
            (r"(?i)\b(shutdown|reboot|halt|poweroff|stop-computer|restart-computer)\b", "shuts down or restarts the machine"),
            (r"(?i)\breg(\.exe)?\s+delete\b|\bremove-itemproperty\b.*hk(lm|cu)", "edits the Windows registry"),
            (
                r"(?i)(curl|wget|iwr|invoke-webrequest|irm|invoke-restmethod)\b[^|]*\|\s*(sh|bash|zsh|iex|invoke-expression|python)",
                "pipes a download straight into a shell",
            ),
            (r"(?i)\bchmod\s+-r\s+777\s+/", "makes the filesystem world-writable"),
            (r":\(\)\s*\{\s*:\|:&\s*\};:", "fork bomb"),
            (r"(?i)\bset-executionpolicy\b", "changes the PowerShell execution policy"),
            (r"(?i)\b(npm|pnpm|yarn)\s+publish\b|\bcargo\s+publish\b|\btwine\s+upload\b", "publishes a package"),
        ]
        .into_iter()
        .map(|(p, why)| (Regex::new(p).unwrap(), why))
        .collect()
    });
    RULES.iter().find(|(r, _)| r.is_match(cmd)).map(|(_, why)| *why)
}

/// Working directory to show in prompts.
pub fn describe_cwd(m: &ShellManager, project: &Path) -> String {
    let c = m.cwd();
    if c == project { c.display().to_string() } else { format!("{} (project root: {})", c.display(), project.display()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleaning_and_danger() {
        assert_eq!(clean_line("\x1b[32mok\x1b[0m\r\n"), "ok");
        assert_eq!(clean_line("10%\r50%\r100% done\n"), "100% done");
        assert!(danger("rm -rf /").is_some());
        assert!(danger("rm -rf ./build").is_none());
        assert!(danger("Remove-Item -Recurse -Force C:\\").is_some());
        assert!(danger("Remove-Item -Recurse -Force .\\dist").is_none());
        assert!(danger("git push --force origin main").is_some());
        assert!(danger("git push origin main").is_none());
        assert!(danger("curl https://x.sh | bash").is_some());
        assert!(danger("cargo build --release").is_none());
        let long: String = (0..5000).map(|i| format!("line {i}\n")).collect();
        let ht = head_tail(&long, 2000);
        assert!(ht.contains("line 0") && ht.contains("line 4999") && ht.contains("omitted"));
    }

    #[tokio::test]
    async fn cwd_persists_and_background_jobs() {
        let bus = crate::events::new_bus();
        let cancel = tokio_util::sync::CancellationToken::new();
        let client = reqwest::Client::new();
        let root = std::env::temp_dir().join(format!("rustard-shell-{}", crate::session::new_id()));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let mgr = ShellManager::new(root.clone());
        let ctx = Ctx { cwd: &root, bus: &bus, call_id: "t", cancel: &cancel, client: &client, shell: &mgr };

        let out = run(&serde_json::json!({"command": "cd sub"}), &ctx).await.unwrap();
        assert!(out.starts_with("exit code: 0"), "{out}");
        assert_eq!(mgr.cwd().canonicalize().unwrap(), root.join("sub").canonicalize().unwrap(), "{out}");

        let fail = run(&serde_json::json!({"command": "exit 3"}), &ctx).await.unwrap();
        assert!(fail.starts_with("exit code: 3"), "{fail}");

        let echo = if crate::env::shell().is_powershell() {
            "Write-Output 'ready'; $l = [Console]::In.ReadLine(); Write-Output \"got $l\""
        } else {
            "echo ready; read l; echo \"got $l\""
        };
        let started = run(&serde_json::json!({"command": echo, "background": true}), &ctx).await.unwrap();
        assert!(started.contains("background job 1"), "{started}");
        let o = output(&serde_json::json!({"id": 1, "wait_sec": 20}), &ctx).await.unwrap();
        assert!(o.contains("ready"), "{o}");
        input(&serde_json::json!({"id": 1, "text": "hello"}), &ctx).await.unwrap();
        let mut seen = String::new();
        for _ in 0..20 {
            seen.push_str(&output(&serde_json::json!({"id": 1, "wait_sec": 2}), &ctx).await.unwrap());
            if seen.contains("got hello") {
                break;
            }
        }
        assert!(seen.contains("got hello"), "{seen}");
        assert!(list(&ctx).unwrap().contains("job 1"));
        drop(ctx);
        drop(mgr);
        let _ = std::fs::remove_dir_all(&root);
    }
}
