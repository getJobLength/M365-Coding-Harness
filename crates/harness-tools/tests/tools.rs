use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use harness_core::{Approval, ApprovalRequest, Approver, Limits, ToolContext};
use serde_json::json;

struct Recorder {
    answer: Approval,
    seen: Mutex<Vec<ApprovalRequest>>,
}

#[async_trait]
impl Approver for Recorder {
    async fn approve(&self, request: &ApprovalRequest) -> Approval {
        self.seen.lock().unwrap().push(request.clone());
        self.answer.clone()
    }
}

fn setup(answer: Approval) -> (tempfile::TempDir, ToolContext, Arc<Recorder>) {
    let dir = tempfile::tempdir().unwrap();
    let root = harness_tools::canonicalize(dir.path()).unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/main.rs"),
        "fn main() {\n    let x = 1;\n    println!(\"{x}\");\n}\n",
    )
    .unwrap();
    std::fs::write(root.join("README.md"), "# demo\nhello world\n").unwrap();
    let rec = Arc::new(Recorder {
        answer,
        seen: Mutex::new(vec![]),
    });
    let ctx = ToolContext {
        root,
        approver: rec.clone(),
        limits: Limits::default(),
        journal: Default::default(),
    };
    (dir, ctx, rec)
}

async fn run(ctx: &ToolContext, tool: &str, args: serde_json::Value) -> Result<String, String> {
    let reg = harness_tools::default_registry();
    reg.get(tool).expect("tool exists").run(args, ctx).await
}

#[tokio::test]
async fn read_file_numbers_lines_and_ranges() {
    let (_d, ctx, _) = setup(Approval::Yes);
    let out = run(
        &ctx,
        "read_file",
        json!({"path": "src/main.rs", "start": 2, "end": 3}),
    )
    .await
    .unwrap();
    assert!(out.contains("2|     let x = 1;"), "{out}");
    assert!(out.contains("[lines 2-3 of 4]"));
    assert!(
        run(&ctx, "read_file", json!({"path": "../x"}))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn grep_and_glob() {
    let (_d, ctx, _) = setup(Approval::Yes);
    let out = run(&ctx, "grep", json!({"pattern": "println"}))
        .await
        .unwrap();
    assert!(out.contains("src/main.rs:3:"), "{out}");
    let out = run(&ctx, "glob", json!({"pattern": "**/*.rs"}))
        .await
        .unwrap();
    assert_eq!(out.trim(), "src/main.rs");
    let out = run(
        &ctx,
        "grep",
        json!({"pattern": "HELLO", "ignore_case": true, "glob": "*.md"}),
    )
    .await
    .unwrap();
    assert!(out.contains("README.md:2:"), "{out}");
}

#[tokio::test]
async fn edit_file_asks_and_applies() {
    let (_d, ctx, rec) = setup(Approval::Yes);
    let out = run(
        &ctx,
        "edit_file",
        json!({"path": "src/main.rs", "old": "let x = 1;", "new": "let x = 2;"}),
    )
    .await
    .unwrap();
    assert_eq!(out, "edited src/main.rs (+1 -1)");
    let seen = rec.seen.lock().unwrap();
    assert!(
        seen[0]
            .preview
            .as_ref()
            .unwrap()
            .contains("+    let x = 2;")
    );
    assert!(
        std::fs::read_to_string(ctx.root.join("src/main.rs"))
            .unwrap()
            .contains("let x = 2;")
    );
}

#[tokio::test]
async fn declined_edit_does_not_write() {
    let (_d, ctx, _) = setup(Approval::No {
        reason: Some("use 3".into()),
    });
    let err = run(
        &ctx,
        "edit_file",
        json!({"path": "src/main.rs", "old": "let x = 1;", "new": "let x = 2;"}),
    )
    .await
    .unwrap_err();
    assert!(err.contains("declined") && err.contains("use 3"), "{err}");
    assert!(
        std::fs::read_to_string(ctx.root.join("src/main.rs"))
            .unwrap()
            .contains("let x = 1;")
    );
}

#[tokio::test]
async fn ambiguous_edit_is_rejected() {
    let (_d, ctx, _) = setup(Approval::Yes);
    std::fs::write(ctx.root.join("a.txt"), "x\nx\n").unwrap();
    let err = run(
        &ctx,
        "edit_file",
        json!({"path": "a.txt", "old": "x", "new": "y"}),
    )
    .await
    .unwrap_err();
    assert!(err.contains("matches 2 times"));
}

#[tokio::test]
async fn write_file_creates_nested() {
    let (_d, ctx, _) = setup(Approval::Yes);
    let out = run(
        &ctx,
        "write_file",
        json!({"path": "new/dir/a.txt", "content": "hi\n"}),
    )
    .await
    .unwrap();
    assert_eq!(out, "created new/dir/a.txt (1 lines)");
}

#[tokio::test]
async fn shell_runs_after_approval_and_trims() {
    let (_d, ctx, rec) = setup(Approval::Yes);
    let command = if cfg!(windows) {
        "1..500 | ForEach-Object { $_ }; [Console]::Error.WriteLine('oops'); exit 3"
    } else {
        "seq 1 500; echo oops >&2; exit 3"
    };
    let out = run(&ctx, "run_shell", json!({ "command": command }))
        .await
        .unwrap();
    assert!(out.starts_with("exit code: 3"), "{out}");
    assert!(out.contains("lines omitted"));
    assert!(out.contains("stderr:\noops"));
    assert_eq!(rec.seen.lock().unwrap()[0].summary, command);
}

#[tokio::test]
async fn shell_timeout() {
    let (_d, ctx, _) = setup(Approval::Yes);
    let err = run(
        &ctx,
        "run_shell",
        json!({"command": if cfg!(windows) { "Start-Sleep 5" } else { "sleep 5" }, "timeout_secs": 1}),
    )
    .await
    .unwrap_err();
    assert!(err.contains("timed out"));
}

#[test]
fn repo_map_caps() {
    let (_d, ctx, _) = setup(Approval::Yes);
    let map = harness_tools::repo_map(&ctx.root, 1);
    assert!(map.starts_with("README.md"), "{map}");
    assert!(map.contains("1 more files"));
}

#[tokio::test]
async fn shell_keeps_quotes_and_failure_codes() {
    let (_d, ctx, _) = setup(Approval::Yes);
    let quoted = if cfg!(windows) {
        r#"Write-Output "a `"b`" 'c'""#
    } else {
        r#"echo "a \"b\" 'c'""#
    };
    let out = run(&ctx, "run_shell", json!({ "command": quoted }))
        .await
        .unwrap();
    assert!(out.starts_with("exit code: 0"), "{out}");
    assert!(out.contains(r#"a "b" 'c'"#), "{out}");

    let fails = "git definitely-not-a-command";
    let out = run(&ctx, "run_shell", json!({ "command": fails }))
        .await
        .unwrap();
    assert!(!out.starts_with("exit code: 0"), "{out}");
}

#[tokio::test]
async fn several_edits_in_one_call_are_one_approval_and_undo_together() {
    let (_d, ctx, rec) = setup(Approval::Yes);
    ctx.journal.begin_turn("rename x");
    let out = run(
        &ctx,
        "edit_file",
        json!({"path": "src/main.rs", "edits": [
            {"old": "let x = 1;", "new": "let y = 2;"},
            {"old": "{x}", "new": "{y}"}
        ]}),
    )
    .await
    .unwrap();
    assert!(out.contains("2 edits"), "{out}");
    assert_eq!(
        rec.seen.lock().unwrap().len(),
        1,
        "one approval for the batch"
    );
    let text = std::fs::read_to_string(ctx.root.join("src/main.rs")).unwrap();
    assert!(text.contains("let y = 2;") && text.contains("{y}"));

    // A failing edit in a batch changes nothing and says which one failed.
    let err = run(
        &ctx,
        "edit_file",
        json!({"path": "src/main.rs", "edits": [
            {"old": "let y = 2;", "new": "let z = 3;"},
            {"old": "not there", "new": "x"}
        ]}),
    )
    .await
    .unwrap_err();
    assert!(err.starts_with("edit 2 of 2:"), "{err}");

    run(
        &ctx,
        "write_file",
        json!({"path": "NEW.md", "content": "hi\n"}),
    )
    .await
    .unwrap();
    let diff = harness_tools::session_diff(&ctx.journal, &ctx.root);
    assert!(
        diff.contains("+    let y = 2;") && diff.contains("+++ b/NEW.md"),
        "{diff}"
    );

    let r = ctx.journal.undo_last().unwrap();
    assert_eq!(r.restored.len(), 2);
    assert!(!ctx.root.join("NEW.md").exists());
    let text = std::fs::read_to_string(ctx.root.join("src/main.rs")).unwrap();
    assert!(text.contains("let x = 1;"));
    assert!(harness_tools::session_diff(&ctx.journal, &ctx.root).is_empty());
}

#[tokio::test]
async fn declined_edit_is_not_journaled() {
    let (_d, ctx, _) = setup(Approval::No { reason: None });
    ctx.journal.begin_turn("t");
    let _ = run(
        &ctx,
        "edit_file",
        json!({"path": "src/main.rs", "old": "let x = 1;", "new": "let x = 2;"}),
    )
    .await;
    assert_eq!(ctx.journal.undoable(), 0);
}
