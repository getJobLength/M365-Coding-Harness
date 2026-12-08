use async_trait::async_trait;
use harness_core::{Tool, ToolContext, ToolSpec};
use serde_json::Value;

use crate::args;
use crate::paths::{display, resolve};
use crate::shell::run_command;

pub struct GitStatus;

#[async_trait]
impl Tool for GitStatus {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_status",
            args: "{}",
            description: "short git status with branch",
            mutating: false,
        }
    }

    async fn run(&self, _args: Value, ctx: &ToolContext) -> Result<String, String> {
        run_command("git", &["status", "--short", "--branch"], ctx, 30).await
    }
}

pub struct GitDiff;

#[async_trait]
impl Tool for GitDiff {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_diff",
            args: "{path?, staged?}",
            description: "git diff of the working tree (or staged changes)",
            mutating: false,
        }
    }

    async fn run(&self, args: Value, ctx: &ToolContext) -> Result<String, String> {
        let mut argv = vec![
            "diff".to_string(),
            "--no-color".into(),
            "--no-ext-diff".into(),
        ];
        if args::opt_bool(&args, "staged").unwrap_or(false) {
            argv.push("--staged".into());
        }
        if let Some(p) = args::opt_str(&args, "path") {
            let path = resolve(&ctx.root, p)?;
            argv.push("--".into());
            argv.push(display(&ctx.root, &path));
        }
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        run_command("git", &refs, ctx, 30).await
    }
}
