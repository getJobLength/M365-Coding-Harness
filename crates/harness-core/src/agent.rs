//! The agent loop: prompt, stream, parse tool calls, approve, run, repeat.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use crate::backend::{BackendError, ChatBackend, ChatRequest};
use crate::context::{ContextBudget, EntryRole, Transcript, estimate_tokens, shorten};
use crate::protocol::{ToolCall, format_tool_result, parse_reply};
use crate::tool::{ToolContext, ToolRegistry};

/// Finds extra rules (source, text) that apply once a tool call has run, such
/// as a folder's own `AGENTS.md` when Copilot reads a file inside it.
pub type FolderRulesHook = Arc<dyn Fn(&ToolCall) -> Vec<(String, String)> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// Model round trips allowed for one user request.
    pub max_steps: usize,
    pub max_calls_per_reply: usize,
    pub budget: ContextBudget,
    /// Retries for throttling and transport errors, with exponential backoff.
    pub retries: usize,
    pub retry_base: Duration,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_steps: 25,
            max_calls_per_reply: 6,
            budget: ContextBudget::default(),
            retries: 3,
            retry_base: Duration::from_secs(2),
        }
    }
}

/// UI hooks. All methods have no-op defaults.
pub trait AgentEvents: Send {
    fn on_text(&mut self, _delta: &str) {}
    fn on_reply_end(&mut self) {}
    fn on_tool_start(&mut self, _call: &ToolCall) {}
    fn on_tool_end(&mut self, _call: &ToolCall, _ok: bool, _output: &str) {}
    fn on_notice(&mut self, _message: &str) {}
}

/// Extra context for a new request, such as files that look relevant.
/// Returns the note to send with the request, and a short line for the UI.
pub type TaskHints = Arc<dyn Fn(&str) -> Option<(String, String)> + Send + Sync>;

/// Events sink that ignores everything.
pub struct NoEvents;
impl AgentEvents for NoEvents {}

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Backend(#[from] BackendError),
    #[error("stopped after {0} steps without a final answer; say \"continue\" to keep going")]
    StepLimit(usize),
}

pub struct Agent {
    backend: Arc<dyn ChatBackend>,
    tools: ToolRegistry,
    ctx: ToolContext,
    system: String,
    config: AgentConfig,
    transcript: Transcript,
    /// read_file args -> (hash of output, transcript index), for dedupe.
    reads: HashMap<String, (u64, usize)>,
    folder_rules_hook: Option<FolderRulesHook>,
    /// Folder rules picked up so far, in the order they were found.
    folder_rules: Vec<(String, String)>,
    hints: Option<TaskHints>,
}

impl Agent {
    pub fn new(
        backend: Arc<dyn ChatBackend>,
        tools: ToolRegistry,
        ctx: ToolContext,
        system: String,
        config: AgentConfig,
    ) -> Self {
        Self {
            backend,
            tools,
            ctx,
            system,
            config,
            transcript: Transcript::default(),
            reads: HashMap::new(),
            folder_rules_hook: None,
            folder_rules: Vec::new(),
            hints: None,
        }
    }

    /// Pick up extra rules after each tool call; see [`FolderRulesHook`].
    pub fn with_folder_rules(mut self, hook: FolderRulesHook) -> Self {
        self.folder_rules_hook = Some(hook);
        self
    }

    /// Sources of the folder rules in use, e.g. `web/AGENTS.md`.
    pub fn folder_rule_sources(&self) -> Vec<&str> {
        self.folder_rules.iter().map(|(s, _)| s.as_str()).collect()
    }

    /// The system prompt plus any folder rules found so far.
    fn system_prompt(&self) -> std::borrow::Cow<'_, str> {
        if self.folder_rules.is_empty() {
            return self.system.as_str().into();
        }
        let mut s = self.system.clone();
        for (source, text) in &self.folder_rules {
            s.push_str(&format!(
                "\nFolder instructions ({source}):\n{}\n",
                text.trim()
            ));
        }
        s.into()
    }

    /// Run the folder rules hook for a finished call and keep new rules.
    fn pick_up_folder_rules(&mut self, call: &ToolCall, events: &mut dyn AgentEvents) {
        let Some(hook) = &self.folder_rules_hook else {
            return;
        };
        for (source, text) in hook(call) {
            if self.folder_rules.iter().any(|(s, _)| *s == source) {
                continue;
            }
            events.on_notice(&format!("following {source}"));
            self.folder_rules.push((source, text));
        }
    }

    /// Attach hints to every new request (see [`TaskHints`]).
    pub fn with_task_hints(mut self, hints: TaskHints) -> Self {
        self.hints = Some(hints);
        self
    }

    pub fn transcript(&self) -> &Transcript {
        &self.transcript
    }

    /// Files changed this session (see [`crate::journal::FileJournal`]).
    pub fn journal(&self) -> &crate::journal::FileJournal {
        &self.ctx.journal
    }

    pub fn root(&self) -> &std::path::Path {
        &self.ctx.root
    }

    /// Put back the files the last request changed, and tell Copilot.
    pub fn undo_last(&mut self) -> Option<crate::journal::UndoReport> {
        let report = self.ctx.journal.undo_last()?;
        let name = |p: &std::path::PathBuf| {
            p.strip_prefix(&self.ctx.root)
                .unwrap_or(p)
                .to_string_lossy()
                .replace('\\', "/")
        };
        let restored: Vec<String> = report.restored.iter().map(name).collect();
        if !restored.is_empty() {
            self.read_cache_clear();
            self.transcript.push(
                EntryRole::User,
                format!(
                    "(I undid your changes to {} from my request \"{}\"; those files are back as they were before it. Read them again before editing.)",
                    restored.join(", "),
                    shorten(&report.label, 80)
                ),
                None,
            );
        }
        Some(report)
    }

    fn read_cache_clear(&mut self) {
        self.reads.clear();
    }

    /// Continue an earlier conversation.
    pub fn restore(&mut self, transcript: Transcript) {
        self.transcript = transcript;
        self.reads.clear();
        self.folder_rules.clear();
    }

    pub fn reset(&mut self) {
        self.transcript = Transcript::default();
        self.reads.clear();
        self.folder_rules.clear();
    }

    /// Estimated tokens the next request would carry.
    pub fn estimated_tokens(&self) -> usize {
        estimate_tokens(&self.system_prompt()) + self.transcript.estimated_tokens()
    }

    /// Notes standing in for older steps that were folded away.
    pub fn summarized(&self) -> usize {
        self.transcript.notes.len()
    }

    pub fn max_input_tokens(&self) -> usize {
        self.config.budget.max_input_tokens
    }

    pub async fn run_task(
        &mut self,
        input: &str,
        events: &mut dyn AgentEvents,
    ) -> Result<String, AgentError> {
        self.transcript.next_step();
        self.ctx.journal.begin_turn(input);
        self.transcript.push(EntryRole::User, input, None);
        if let Some((note, summary)) = self.hints.as_ref().and_then(|h| h(input)) {
            events.on_notice(&summary);
            self.transcript.push(
                EntryRole::Tool,
                note,
                Some("[relevant-file hints elided]".into()),
            );
        }

        for _ in 0..self.config.max_steps {
            let system = self.system_prompt().into_owned();
            let fixed = estimate_tokens(&system);
            let report = self.config.budget.compact(&mut self.transcript, fixed);
            if report.changed() {
                events.on_notice(&format!(
                    "context compacted: {} results elided, {} old entries summarized (~{} tokens)",
                    report.stubbed, report.dropped, report.tokens_after
                ));
                self.forget_compacted_reads();
            }
            if report.still_over {
                events.on_notice(&format!(
                    "context still over budget (~{} tokens); the backend may reject it",
                    report.tokens_after
                ));
            }

            let request = self.transcript.to_request(&system);
            let reply = self.call_backend(&request, events).await?;
            events.on_reply_end();
            self.transcript
                .push(EntryRole::Assistant, reply.as_str(), None);

            let parsed = parse_reply(&reply);
            if parsed.is_final() {
                return Ok(parsed.text);
            }

            self.transcript.next_step();
            for err in &parsed.errors {
                let msg = format!(
                    "<tool_result tool=\"protocol\" status=\"error\">\n{err}\nUse a ```tool_call block containing one JSON object: {{\"tool\": \"name\", \"args\": {{...}}}}\n</tool_result>"
                );
                self.transcript
                    .push(EntryRole::Tool, msg, Some("[protocol error elided]".into()));
            }
            for (n, call) in parsed.calls.iter().enumerate() {
                if n >= self.config.max_calls_per_reply {
                    let msg = format_tool_result(
                        call,
                        false,
                        &format!(
                            "skipped: at most {} calls per reply",
                            self.config.max_calls_per_reply
                        ),
                    );
                    self.transcript.push(EntryRole::Tool, msg, None);
                    continue;
                }
                events.on_tool_start(call);
                let (ok, output) = self.run_tool(call).await;
                events.on_tool_end(call, ok, &output);
                if ok {
                    self.pick_up_folder_rules(call, events);
                }
                let (output, fresh_read) = self.dedupe_read(call, ok, output);
                let rendered = format_tool_result(call, ok, &output);
                let stub = format!(
                    "<tool_result tool=\"{}\" status=\"{}\">[output elided to save context; args: {}]</tool_result>",
                    call.tool,
                    if ok { "ok" } else { "error" },
                    shorten(&call.args.to_string(), 120)
                );
                let idx = self.transcript.push(EntryRole::Tool, rendered, Some(stub));
                if fresh_read && let Some(entry) = self.reads.get_mut(&read_key(call)) {
                    entry.1 = idx;
                }
            }
        }
        Err(AgentError::StepLimit(self.config.max_steps))
    }

    async fn call_backend(
        &self,
        request: &ChatRequest,
        events: &mut dyn AgentEvents,
    ) -> Result<String, BackendError> {
        let mut attempt = 0;
        loop {
            let result = {
                let mut sink = |d: &str| events.on_text(d);
                self.backend.complete(request, &mut sink).await
            };
            match result {
                Ok(reply) => return Ok(reply),
                Err(e) if e.is_retryable() && attempt < self.config.retries => {
                    let wait = self.config.retry_base * 2u32.pow(attempt as u32);
                    events.on_notice(&format!("{e}; retrying in {}s", wait.as_secs()));
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn run_tool(&self, call: &ToolCall) -> (bool, String) {
        let Some(tool) = self.tools.get(&call.tool) else {
            return (
                false,
                format!(
                    "unknown tool `{}`. Available: {}",
                    call.tool,
                    self.tools.names().join(", ")
                ),
            );
        };
        match tool.run(call.args.clone(), &self.ctx).await {
            Ok(out) => (true, out),
            Err(err) => (false, err),
        }
    }

    /// Replace a repeated, unchanged read with a pointer to the earlier one,
    /// as long as that earlier result is still in the context.
    /// Returns the output to send and whether it was recorded as a new read.
    fn dedupe_read(&mut self, call: &ToolCall, ok: bool, output: String) -> (String, bool) {
        if !ok || call.tool != "read_file" {
            return (output, false);
        }
        let key = read_key(call);
        let mut h = DefaultHasher::new();
        output.hash(&mut h);
        let hash = h.finish();
        if let Some(&(prev, idx)) = self.reads.get(&key) {
            let still_visible = self
                .transcript
                .entries
                .get(idx)
                .is_some_and(|e| !e.compacted);
            if prev == hash && still_visible {
                return (
                    "(unchanged since your earlier read of this range; see above)".into(),
                    false,
                );
            }
        }
        self.reads.insert(key, (hash, usize::MAX));
        (output, true)
    }

    fn forget_compacted_reads(&mut self) {
        let entries = &self.transcript.entries;
        self.reads
            .retain(|_, (_, idx)| entries.get(*idx).is_some_and(|e| !e.compacted));
    }
}

fn read_key(call: &ToolCall) -> String {
    call.args.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::ScriptedBackend;
    use crate::tool::{AlwaysApprove, Limits, Tool, ToolSpec};
    use async_trait::async_trait;
    use serde_json::Value;

    struct Echo;

    #[async_trait]
    impl Tool for Echo {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "read_file",
                args: "{path}",
                description: "echo",
                mutating: false,
            }
        }
        async fn run(&self, args: Value, _ctx: &ToolContext) -> Result<String, String> {
            Ok(format!(
                "contents of {}",
                args["path"].as_str().unwrap_or("?")
            ))
        }
    }

    fn agent(backend: Arc<ScriptedBackend>) -> Agent {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(Echo));
        let ctx = ToolContext {
            root: std::env::temp_dir(),
            approver: Arc::new(AlwaysApprove),
            limits: Limits::default(),
            journal: Default::default(),
        };
        Agent::new(backend, tools, ctx, "system".into(), AgentConfig::default())
    }

    #[tokio::test]
    async fn runs_tool_then_finishes() {
        let backend = Arc::new(ScriptedBackend::new([
            "```tool_call\n{\"tool\":\"read_file\",\"args\":{\"path\":\"a.rs\"}}\n```",
            "Done: a.rs looks fine.",
        ]));
        let mut a = agent(backend.clone());
        let out = a.run_task("check a.rs", &mut NoEvents).await.unwrap();
        assert_eq!(out, "Done: a.rs looks fine.");
        let reqs = backend.requests();
        assert_eq!(reqs.len(), 2);
        let last = &reqs[1].messages.last().unwrap().content;
        assert!(last.contains("contents of a.rs"), "{last}");
    }

    #[tokio::test]
    async fn unknown_tool_is_reported_to_model() {
        let backend = Arc::new(ScriptedBackend::new([
            "```tool_call\n{\"tool\":\"delete_everything\"}\n```",
            "ok",
        ]));
        let mut a = agent(backend.clone());
        a.run_task("go", &mut NoEvents).await.unwrap();
        let last = backend.requests()[1]
            .messages
            .last()
            .unwrap()
            .content
            .clone();
        assert!(last.contains("unknown tool `delete_everything`"));
    }

    #[tokio::test]
    async fn repeated_unchanged_read_is_deduped() {
        let call = "```tool_call\n{\"tool\":\"read_file\",\"args\":{\"path\":\"a.rs\"}}\n```";
        let backend = Arc::new(ScriptedBackend::new([call, call, "done"]));
        let mut a = agent(backend.clone());
        a.run_task("go", &mut NoEvents).await.unwrap();
        let last = backend.requests()[2]
            .messages
            .last()
            .unwrap()
            .content
            .clone();
        assert!(last.contains("unchanged since your earlier read"), "{last}");
    }

    #[tokio::test]
    async fn folder_rules_join_the_system_prompt_once() {
        let call = "```tool_call\n{\"tool\":\"read_file\",\"args\":{\"path\":\"web/a.ts\"}}\n```";
        let backend = Arc::new(ScriptedBackend::new([call, call, "done"]));
        let hook: FolderRulesHook = Arc::new(|call: &ToolCall| {
            let path = call.args["path"].as_str().unwrap_or("");
            if path.starts_with("web/") {
                vec![("web/AGENTS.md".to_string(), "use pnpm".to_string())]
            } else {
                Vec::new()
            }
        });
        let mut a = agent(backend.clone()).with_folder_rules(hook);
        let before = a.estimated_tokens();

        struct Notices(Vec<String>);
        impl AgentEvents for Notices {
            fn on_notice(&mut self, m: &str) {
                self.0.push(m.to_string());
            }
        }
        let mut ev = Notices(Vec::new());
        a.run_task("go", &mut ev).await.unwrap();
        assert_eq!(ev.0, ["following web/AGENTS.md"]);

        let reqs = backend.requests();
        assert!(!reqs[0].system.contains("use pnpm"));
        assert_eq!(
            reqs[1]
                .system
                .matches("Folder instructions (web/AGENTS.md)")
                .count(),
            1
        );
        assert!(reqs[2].system.contains("use pnpm"));
        assert_eq!(a.folder_rule_sources(), ["web/AGENTS.md"]);
        assert!(a.estimated_tokens() > before);

        a.reset();
        assert!(a.folder_rule_sources().is_empty());
        assert_eq!(a.estimated_tokens(), before);
    }

    #[tokio::test]
    async fn task_hints_go_with_the_request() {
        let backend = Arc::new(ScriptedBackend::new(["ok"]));
        let mut a = agent(backend.clone()).with_task_hints(Arc::new(|task: &str| {
            task.contains("parser").then(|| {
                (
                    "- src/parser.rs".to_string(),
                    "likely files: src/parser.rs".to_string(),
                )
            })
        }));
        struct Notes(Vec<String>);
        impl AgentEvents for Notes {
            fn on_notice(&mut self, m: &str) {
                self.0.push(m.to_string());
            }
        }
        let mut notes = Notes(vec![]);
        a.run_task("fix the parser", &mut notes).await.unwrap();
        let first = &backend.requests()[0].messages[0].content;
        assert!(
            first.starts_with("fix the parser") && first.contains("- src/parser.rs"),
            "{first}"
        );
        assert_eq!(notes.0, ["likely files: src/parser.rs"]);
        a.run_task("thanks", &mut NoEvents)
            .await
            .unwrap_or_default();
    }

    #[test]
    fn dropped_replies_are_noted_with_their_calls() {
        let mut t = Transcript::default();
        for i in 0..4 {
            t.next_step();
            t.push(
                EntryRole::User,
                format!("req {i} {}", "x".repeat(4_000)),
                None,
            );
            t.push(
                EntryRole::Assistant,
                "Checking.\n```tool_call\n{\"tool\":\"read_file\",\"args\":{\"path\":\"src/a.rs\"}}\n```",
                None,
            );
        }
        t.next_step();
        t.push(EntryRole::User, "now", None);
        let budget = ContextBudget {
            max_input_tokens: 600,
            keep_recent_steps: 1,
            ..Default::default()
        };
        budget.compact(&mut t, 0);
        assert!(
            t.notes
                .iter()
                .any(|n| n == "you said: Checking.; then called read_file(src/a.rs)"),
            "{:?}",
            t.notes
        );
    }

    #[tokio::test]
    async fn step_limit() {
        let call = "```tool_call\n{\"tool\":\"read_file\",\"args\":{\"path\":\"x\"}}\n```";
        let backend = Arc::new(ScriptedBackend::new(vec![call; 30]));
        let mut a = agent(backend);
        a.config.max_steps = 3;
        let err = a.run_task("loop", &mut NoEvents).await.unwrap_err();
        assert!(matches!(err, AgentError::StepLimit(3)));
    }
}
