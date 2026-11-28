//! What the agent knows about the machine: which shell it drives, which developer tools are on
//! PATH, and the state of the git repo. Fed into the system prompt so the model picks commands
//! that actually exist and uses the right shell syntax.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellKind {
    /// PowerShell 7+ (`pwsh`): supports `&&` / `||`.
    Pwsh,
    /// Windows PowerShell 5.1 (`powershell.exe`).
    WindowsPowerShell,
    Bash,
    Sh,
}

impl ShellKind {
    pub fn program(self) -> &'static str {
        match self {
            ShellKind::Pwsh => "pwsh",
            ShellKind::WindowsPowerShell => "powershell.exe",
            ShellKind::Bash => "bash",
            ShellKind::Sh => "sh",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            ShellKind::Pwsh => "PowerShell 7 (pwsh)",
            ShellKind::WindowsPowerShell => "Windows PowerShell 5.1",
            ShellKind::Bash => "bash",
            ShellKind::Sh => "sh",
        }
    }
    #[allow(dead_code)]
    pub fn is_powershell(self) -> bool {
        matches!(self, ShellKind::Pwsh | ShellKind::WindowsPowerShell)
    }
}

/// Finds an executable on PATH (honours PATHEXT-style extensions on Windows).
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".into()).split(';').map(|e| e.to_lowercase()).collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&path) {
        for ext in &exts {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        if cfg!(windows) && dir.join(name).is_file() && name.contains('.') {
            return Some(dir.join(name));
        }
    }
    None
}

pub fn shell() -> ShellKind {
    static S: OnceLock<ShellKind> = OnceLock::new();
    *S.get_or_init(|| {
        if let Ok(forced) = std::env::var("RUSTARD_SHELL") {
            return match forced.to_lowercase().as_str() {
                "pwsh" => ShellKind::Pwsh,
                "powershell" => ShellKind::WindowsPowerShell,
                "sh" => ShellKind::Sh,
                _ => ShellKind::Bash,
            };
        }
        if cfg!(windows) {
            if which("pwsh").is_some() { ShellKind::Pwsh } else { ShellKind::WindowsPowerShell }
        } else if which("bash").is_some() {
            ShellKind::Bash
        } else {
            ShellKind::Sh
        }
    })
}

const TOOLS: [&str; 34] = [
    "git", "gh", "node", "npm", "npx", "pnpm", "yarn", "bun", "deno", "python", "python3", "py", "pip", "uv", "poetry", "cargo", "rustc",
    "go", "java", "javac", "mvn", "gradle", "dotnet", "gcc", "clang", "cmake", "make", "docker", "kubectl", "curl", "rg", "code", "wsl",
    "ffmpeg",
];

/// Developer tools found on PATH (computed once).
pub fn tools() -> &'static [String] {
    static T: OnceLock<Vec<String>> = OnceLock::new();
    T.get_or_init(|| {
        TOOLS
            .iter()
            .filter(|t| !(cfg!(not(windows)) && **t == "wsl"))
            .filter(|t| which(t).is_some_and(|p| !p.to_string_lossy().to_lowercase().contains("windowsapps\\python")))
            .map(|t| t.to_string())
            .collect()
    })
}

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).current_dir(cwd).env("GIT_PAGER", "cat").output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// Short git snapshot (branch, changed files, recent commits), or None outside a repo.
pub fn git_summary(cwd: &Path) -> Option<String> {
    if !tools().iter().any(|t| t == "git") {
        return None;
    }
    let branch = git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    let status = git(cwd, &["status", "--porcelain"]).unwrap_or_default();
    let changed: Vec<&str> = status.lines().collect();
    let log = git(cwd, &["log", "--oneline", "-5"]).unwrap_or_default();
    let mut s = format!("Current branch: {branch}\n");
    if changed.is_empty() {
        s.push_str("Working tree: clean\n");
    } else {
        s.push_str(&format!("Working tree: {} changed file(s)\n", changed.len()));
        for l in changed.iter().take(15) {
            s.push_str(&format!("  {l}\n"));
        }
        if changed.len() > 15 {
            s.push_str(&format!("  … {} more\n", changed.len() - 15));
        }
    }
    if !log.is_empty() {
        s.push_str("Recent commits:\n");
        for l in log.lines() {
            s.push_str(&format!("  {l}\n"));
        }
    }
    Some(s)
}
