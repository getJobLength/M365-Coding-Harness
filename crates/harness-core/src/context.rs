//! Transcript and context budget.
//!
//! Copilot (via Substrate) gets the whole conversation on every turn and has
//! no prompt caching, so the harness decides exactly what is resent:
//! old tool output is shrunk to stubs first, then the oldest turns are folded
//! into short notes.

use serde::{Deserialize, Serialize};

use crate::backend::{ChatMessage, ChatRequest, ChatRole};

/// Rough token estimate (about four bytes per token for code and English).
pub fn estimate_tokens(s: &str) -> usize {
    s.len().div_ceil(4)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryRole {
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub role: EntryRole,
    pub content: String,
    /// Model round trip this entry belongs to.
    pub step: usize,
    /// Short replacement used once the entry is compacted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stub: Option<String>,
    #[serde(default)]
    pub compacted: bool,
}

impl Entry {
    pub fn visible(&self) -> &str {
        match (&self.stub, self.compacted) {
            (Some(stub), true) => stub,
            _ => &self.content,
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Transcript {
    pub entries: Vec<Entry>,
    /// One-line summaries of entries that were dropped.
    pub notes: Vec<String>,
    pub step: usize,
}

impl Transcript {
    pub fn next_step(&mut self) {
        self.step += 1;
    }

    pub fn push(
        &mut self,
        role: EntryRole,
        content: impl Into<String>,
        stub: Option<String>,
    ) -> usize {
        self.entries.push(Entry {
            role,
            content: content.into(),
            step: self.step,
            stub,
            compacted: false,
        });
        self.entries.len() - 1
    }

    pub fn notes_text(&self) -> Option<String> {
        if self.notes.is_empty() {
            return None;
        }
        let mut s = String::from("Summary of earlier work in this session:\n");
        for n in &self.notes {
            s.push_str("- ");
            s.push_str(n);
            s.push('\n');
        }
        Some(s)
    }

    pub fn estimated_tokens(&self) -> usize {
        self.entries
            .iter()
            .map(|e| estimate_tokens(e.visible()))
            .sum::<usize>()
            + self.notes_text().map(|n| estimate_tokens(&n)).unwrap_or(0)
    }

    /// Build the request, merging consecutive messages of the same role.
    /// Tool results are sent as user messages.
    pub fn to_request(&self, system: &str) -> ChatRequest {
        let mut messages: Vec<ChatMessage> = Vec::new();
        let mut push = |role: ChatRole, text: &str| {
            if let Some(last) = messages.last_mut()
                && last.role == role
            {
                last.content.push_str("\n\n");
                last.content.push_str(text);
                return;
            }
            messages.push(ChatMessage {
                role,
                content: text.to_string(),
            });
        };
        if let Some(notes) = self.notes_text() {
            push(ChatRole::User, &notes);
        }
        for e in &self.entries {
            let role = match e.role {
                EntryRole::Assistant => ChatRole::Assistant,
                EntryRole::User | EntryRole::Tool => ChatRole::User,
            };
            push(role, e.visible());
        }
        ChatRequest {
            system: system.to_string(),
            messages,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ContextBudget {
    /// Upper bound for system prompt plus transcript, in estimated tokens.
    pub max_input_tokens: usize,
    /// Tool output from this many most recent steps is never stubbed.
    pub keep_recent_steps: usize,
    /// Cap for the notes that replace dropped entries.
    pub max_notes_tokens: usize,
}

impl Default for ContextBudget {
    fn default() -> Self {
        Self {
            max_input_tokens: 24_000,
            keep_recent_steps: 2,
            max_notes_tokens: 1_500,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CompactionReport {
    pub stubbed: usize,
    pub dropped: usize,
    pub tokens_after: usize,
    pub still_over: bool,
}

impl CompactionReport {
    pub fn changed(&self) -> bool {
        self.stubbed > 0 || self.dropped > 0
    }
}

impl ContextBudget {
    pub fn compact(&self, t: &mut Transcript, fixed_tokens: usize) -> CompactionReport {
        let mut report = CompactionReport::default();
        let limit = self.max_input_tokens.saturating_sub(fixed_tokens);
        let over = |t: &Transcript| t.estimated_tokens() > limit;

        // 1. Stub old tool results, then old assistant replies, oldest first.
        let cutoff = t.step.saturating_sub(self.keep_recent_steps);
        for pass in [EntryRole::Tool, EntryRole::Assistant] {
            for i in 0..t.entries.len() {
                if !over(t) {
                    break;
                }
                let e = &mut t.entries[i];
                if e.compacted || e.step >= cutoff || e.role != pass {
                    continue;
                }
                if e.stub.is_none() && e.role == EntryRole::Assistant {
                    e.stub = Some(shorten(&e.content, 240));
                }
                if e.stub.is_some() {
                    e.compacted = true;
                    report.stubbed += 1;
                }
            }
        }

        // 2. Fold the oldest entries into notes. Never drop the latest user
        //    request or anything from the current step.
        while over(t) && !t.entries.is_empty() {
            let latest_user = t.entries.iter().rposition(|e| e.role == EntryRole::User);
            if latest_user == Some(0) || t.entries[0].step >= t.step {
                break;
            }
            let e = t.entries.remove(0);
            report.dropped += 1;
            t.notes.push(note_for(&e));
            while t.notes.len() > 1
                && t.notes.iter().map(|n| estimate_tokens(n)).sum::<usize>() > self.max_notes_tokens
            {
                t.notes.remove(0);
            }
        }

        report.tokens_after = t.estimated_tokens() + fixed_tokens;
        report.still_over = over(t);
        report
    }
}

fn note_for(e: &Entry) -> String {
    match e.role {
        EntryRole::User => format!("user asked: {}", shorten(&e.content, 200)),
        EntryRole::Assistant => {
            let parsed = crate::protocol::parse_reply(&e.content);
            let mut note = String::from("you ");
            if !parsed.text.trim().is_empty() {
                note.push_str(&format!("said: {}", shorten(&parsed.text, 140)));
            }
            if !parsed.calls.is_empty() {
                let calls: Vec<String> = parsed
                    .calls
                    .iter()
                    .map(|c| {
                        let target = ["path", "pattern", "command"]
                            .iter()
                            .find_map(|k| c.args.get(*k).and_then(|v| v.as_str()))
                            .map(|t| format!("({})", shorten(t, 60)))
                            .unwrap_or_default();
                        format!("{}{target}", c.tool)
                    })
                    .collect();
                if note.len() > 4 {
                    note.push_str("; then ");
                }
                note.push_str(&format!("called {}", calls.join(", ")));
            }
            if note == "you " {
                note.push_str("replied (empty)");
            }
            note
        }
        EntryRole::Tool => shorten(e.stub.as_deref().unwrap_or(&e.content), 160),
    }
}

/// First `max` characters on one line, with an ellipsis when cut.
pub fn shorten(s: &str, max: usize) -> String {
    let one_line: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= max {
        one_line
    } else {
        let cut: String = one_line.chars().take(max).collect();
        format!("{cut}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn big(n: usize) -> String {
        "x".repeat(n)
    }

    #[test]
    fn merges_tool_results_into_user_messages() {
        let mut t = Transcript::default();
        t.push(EntryRole::User, "fix it", None);
        t.push(EntryRole::Assistant, "call", None);
        t.push(EntryRole::Tool, "r1", None);
        t.push(EntryRole::Tool, "r2", None);
        let req = t.to_request("sys");
        assert_eq!(req.messages.len(), 3);
        assert_eq!(req.messages[2].content, "r1\n\nr2");
    }

    #[test]
    fn stubs_old_tool_output_first() {
        let mut t = Transcript {
            step: 1,
            ..Default::default()
        };
        t.push(EntryRole::User, "task", None);
        t.push(EntryRole::Assistant, "read", None);
        t.next_step();
        t.push(EntryRole::Tool, big(40_000), Some("[elided read]".into()));
        t.next_step();
        t.next_step();
        t.next_step();
        t.push(EntryRole::Tool, big(400), Some("[elided]".into()));
        let budget = ContextBudget {
            max_input_tokens: 2_000,
            ..Default::default()
        };
        let r = budget.compact(&mut t, 100);
        assert_eq!(r.stubbed, 1);
        assert_eq!(r.dropped, 0);
        assert!(!r.still_over);
        assert_eq!(t.entries[2].visible(), "[elided read]");
        assert!(!t.entries[3].compacted, "recent output must stay");
    }

    #[test]
    fn folds_oldest_turns_into_notes_but_keeps_current_request() {
        let mut t = Transcript::default();
        for i in 0..6 {
            t.next_step();
            t.push(
                EntryRole::User,
                format!("old request {i} {}", big(2_000)),
                None,
            );
            t.push(EntryRole::Assistant, big(2_000), None);
        }
        t.next_step();
        t.push(EntryRole::User, "current request", None);
        let budget = ContextBudget {
            max_input_tokens: 1_500,
            keep_recent_steps: 1,
            ..Default::default()
        };
        let r = budget.compact(&mut t, 0);
        assert!(r.dropped > 0);
        assert!(t.entries.iter().any(|e| e.content == "current request"));
        assert!(!t.notes.is_empty());
        let req = t.to_request("");
        assert!(
            req.messages[0]
                .content
                .starts_with("Summary of earlier work")
        );
    }
}
