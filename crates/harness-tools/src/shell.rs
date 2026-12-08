use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::{ApprovalKind, ApprovalRequest, Tool, ToolContext, ToolSpec};
use serde_json::Value;
use tokio::process::Command;

use crate::args;
use crate::text::{cap_bytes, head_tail, strip_ansi};

pub struct RunShell;

#[async_trait]
impl Tool for RunShell {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "run_shell",
            args: "{command, timeout_secs?}",
            description: if cfg!(windows) {
                "run a Windows PowerShell 5.1 command in the repo root (user approves first; no sh/bash, use PowerShell syntax); output is trimmed to head and tail"
            } else {
                "run a shell command (sh) in the repo root (user approves first); output is trimmed to head and tail"
            },
            mutating: true,
        }
    }

    async fn run(&self, args: Value, ctx: &ToolContext) -> Result<String, String> {
        let command = args::str(&args, "command")?.trim().to_string();
        if command.is_empty() {
            return Err("empty command".into());
        }
        let timeout = args::opt_usize(&args, "timeout_secs")
            .map(|s| s as u64)
            .unwrap_or(ctx.limits.shell_timeout_secs)
            .clamp(1, 1800);
        ctx.approve(ApprovalRequest {
            kind: ApprovalKind::Shell,
            tool: "run_shell".into(),
            summary: command.clone(),
            preview: None,
            path: None,
        })
        .await?;
        run_prepared(shell_command(&command), SHELL_NAME, ctx, timeout).await
    }
}

/// The shell `run_shell` and the TUI's `!cmd` use.
pub const SHELL_NAME: &str = if cfg!(windows) { "powershell" } else { "sh" };

/// A command that runs `script` in the platform shell: `sh -c` on Unix,
/// Windows PowerShell on Windows. The script goes to PowerShell base64-encoded,
/// so its quotes reach it untouched, and its exit code is kept.
pub fn shell_command(script: &str) -> Command {
    #[cfg(windows)]
    {
        use base64::Engine;
        let wrapped = format!(
            "$ProgressPreference = 'SilentlyContinue'\n\
             [Console]::OutputEncoding = [System.Text.Encoding]::UTF8\n\
             {script}\n\
             $harnessOk = $?\n\
             if (-not $harnessOk) {{ if ($LASTEXITCODE) {{ exit $LASTEXITCODE }} else {{ exit 1 }} }}\n"
        );
        let utf16: Vec<u8> = wrapped.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
        let mut cmd = Command::new("powershell.exe");
        cmd.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
            &encoded,
        ]);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(script);
        cmd
    }
}

/// Run a program in the workspace root and format its trimmed output.
pub(crate) async fn run_command(
    program: &str,
    argv: &[&str],
    ctx: &ToolContext,
    timeout_secs: u64,
) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(argv);
    run_prepared(cmd, program, ctx, timeout_secs).await
}

async fn run_prepared(
    mut cmd: Command,
    program: &str,
    ctx: &ToolContext,
    timeout_secs: u64,
) -> Result<String, String> {
    let child = cmd
        .current_dir(&ctx.root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("NO_COLOR", "1")
        .env("CLICOLOR", "0")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot start {program}: {e}"))?;

    let output =
        match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output())
            .await
        {
            Ok(res) => res.map_err(|e| format!("{program} failed: {e}"))?,
            Err(_) => return Err(format!("timed out after {timeout_secs}s (process killed)")),
        };

    let limits = &ctx.limits;
    let fmt = |bytes: &[u8]| {
        let s = strip_ansi(&String::from_utf8_lossy(bytes));
        head_tail(
            s.trim_end(),
            limits.shell_head_lines,
            limits.shell_tail_lines,
        )
    };
    let stdout = fmt(&output.stdout);
    let stderr = fmt(&output.stderr);
    let code = output
        .status
        .code()
        .map(|c| c.to_string())
        .unwrap_or_else(|| "killed by signal".into());

    let mut out = format!("exit code: {code}\n");
    if !stdout.is_empty() {
        out.push_str("stdout:\n");
        out.push_str(&stdout);
        out.push('\n');
    }
    if !stderr.is_empty() {
        out.push_str("stderr:\n");
        out.push_str(&stderr);
        out.push('\n');
    }
    Ok(cap_bytes(out, limits.max_output_bytes))
}
