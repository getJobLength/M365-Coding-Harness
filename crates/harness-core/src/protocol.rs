//! Prompt-level tool protocol.
//!
//! Copilot has no native function calling, so the model is asked to emit
//! fenced blocks like:
//!
//! ~~~text
//! ```tool_call
//! {"tool": "read_file", "args": {"path": "src/main.rs"}}
//! ```
//! ~~~
//!
//! The parser is deliberately forgiving: chat front-ends tend to re-label
//! fences as `json`, escape underscores, or wrap calls in XML-ish tags.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub tool: String,
    #[serde(default = "empty_args")]
    pub args: Value,
}

fn empty_args() -> Value {
    Value::Object(Default::default())
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct ParsedReply {
    /// The reply with tool-call blocks removed, trimmed.
    pub text: String,
    /// Calls in the order they appeared.
    pub calls: Vec<ToolCall>,
    /// Problems with blocks that were clearly meant as tool calls.
    pub errors: Vec<String>,
}

impl ParsedReply {
    pub fn is_final(&self) -> bool {
        self.calls.is_empty() && self.errors.is_empty()
    }
}

const TOOL_FENCE_TAGS: &[&str] = &["tool_call", "tool-call", "toolcall", "tool_call json"];

pub fn parse_reply(reply: &str) -> ParsedReply {
    let mut out = ParsedReply::default();
    let mut text = String::new();
    let lines: Vec<&str> = reply.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();

        // XML-ish form: <tool_call> ... </tool_call>
        if let Some(rest) = trimmed.strip_prefix("<tool_call>") {
            let mut body = String::new();
            let mut closed = false;
            let mut cur = rest.to_string();
            let mut j = i;
            loop {
                if let Some(idx) = cur.find("</tool_call>") {
                    body.push_str(&cur[..idx]);
                    closed = true;
                    break;
                }
                body.push_str(&cur);
                body.push('\n');
                j += 1;
                if j >= lines.len() {
                    break;
                }
                cur = lines[j].to_string();
            }
            if closed {
                collect_calls(&body, true, &mut out);
                i = j + 1;
                continue;
            }
        }

        if let Some((fence, info)) = fence_open(trimmed) {
            // Find the closing fence (same character, at least three of them).
            let fch = fence.chars().next().unwrap_or('`');
            let mut j = i + 1;
            let mut body = String::new();
            let mut closed = false;
            while j < lines.len() {
                let t = lines[j].trim();
                if t.len() >= 3 && t.chars().all(|c| c == fch) {
                    closed = true;
                    break;
                }
                body.push_str(lines[j]);
                body.push('\n');
                j += 1;
            }
            // Index one past the last line that belongs to this block.
            let next = if closed { j + 1 } else { lines.len() };

            let info_l = info.to_ascii_lowercase();
            let explicit = TOOL_FENCE_TAGS.contains(&info_l.as_str());
            if explicit || info_l.is_empty() || info_l == "json" {
                let before = out.calls.len() + out.errors.len();
                collect_calls(&body, explicit, &mut out);
                if out.calls.len() + out.errors.len() > before {
                    i = next;
                    continue;
                }
            }
            // Not a tool block: keep it as text.
            for l in &lines[i..next] {
                text.push_str(l);
                text.push('\n');
            }
            i = next;
            continue;
        }

        text.push_str(line);
        text.push('\n');
        i += 1;
    }

    out.text = text.trim().to_string();
    out
}

fn fence_open(trimmed: &str) -> Option<(&'static str, &str)> {
    for fence in ["```", "~~~"] {
        if let Some(rest) = trimmed.strip_prefix(fence) {
            let rest = rest.trim_start_matches(fence.chars().next().unwrap());
            return Some((fence, rest.trim()));
        }
    }
    None
}

/// Parse a block body into calls. `explicit` means the block was labelled as a
/// tool call, so a parse failure is reported back to the model.
fn collect_calls(body: &str, explicit: bool, out: &mut ParsedReply) {
    let body = body.trim();
    if body.is_empty() {
        if explicit {
            out.errors.push("empty tool_call block".into());
        }
        return;
    }
    let value = match serde_json::from_str::<Value>(body) {
        Ok(v) => v,
        Err(first) => match serde_json::from_str::<Value>(&unescape_markdown(body)) {
            Ok(v) => v,
            Err(_) => {
                if explicit {
                    out.errors
                        .push(format!("tool_call block is not valid JSON: {first}"));
                }
                return;
            }
        },
    };
    let items = match value {
        Value::Array(items) => items,
        other => vec![other],
    };
    for item in items {
        match item {
            Value::Object(ref map) if map.contains_key("tool") => {
                match serde_json::from_value::<ToolCall>(item.clone()) {
                    Ok(call) => out.calls.push(call),
                    Err(e) => out.errors.push(format!("invalid tool_call: {e}")),
                }
            }
            _ if explicit => out
                .errors
                .push("tool_call must be an object with a \"tool\" field".into()),
            _ => {}
        }
    }
}

/// Undo markdown escaping that chat front-ends sometimes add (`\_`, `\*`).
fn unescape_markdown(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(&next) = chars.peek()
            && matches!(next, '_' | '*' | '[' | ']' | '#' | '`' | '~' | '>')
        {
            out.push(next);
            chars.next();
            continue;
        }
        out.push(c);
    }
    out
}

/// Render a tool result for the model.
pub fn format_tool_result(call: &ToolCall, ok: bool, output: &str) -> String {
    let status = if ok { "ok" } else { "error" };
    format!(
        "<tool_result tool=\"{}\" status=\"{}\">\n{}\n</tool_result>",
        call.tool,
        status,
        output.trim_end()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plain_text_is_final() {
        let p = parse_reply("All done. I fixed the bug.");
        assert!(p.is_final());
        assert_eq!(p.text, "All done. I fixed the bug.");
    }

    #[test]
    fn parses_explicit_block() {
        let reply = "Let me look.\n```tool_call\n{\"tool\":\"read_file\",\"args\":{\"path\":\"src/main.rs\"}}\n```\n";
        let p = parse_reply(reply);
        assert_eq!(p.calls.len(), 1);
        assert_eq!(p.calls[0].tool, "read_file");
        assert_eq!(p.calls[0].args, json!({"path": "src/main.rs"}));
        assert_eq!(p.text, "Let me look.");
    }

    #[test]
    fn parses_json_fence_with_tool_key_and_multiple_blocks() {
        let reply = "```json\n{\"tool\":\"glob\",\"args\":{\"pattern\":\"**/*.rs\"}}\n```\n```tool_call\n{\"tool\":\"git_status\"}\n```";
        let p = parse_reply(reply);
        assert_eq!(p.calls.len(), 2);
        assert_eq!(p.calls[1].args, json!({}));
    }

    #[test]
    fn ordinary_json_code_is_kept_as_text() {
        let reply = "Example config:\n```json\n{\"name\": \"x\"}\n```";
        let p = parse_reply(reply);
        assert!(p.is_final());
        assert!(p.text.contains("\"name\""));
    }

    #[test]
    fn unescapes_markdown_underscores() {
        let reply =
            "```tool_call\n{\"tool\":\"read\\_file\",\"args\":{\"path\":\"a\\_b.rs\"}}\n```";
        let p = parse_reply(reply);
        assert_eq!(p.calls.len(), 1, "{:?}", p.errors);
        assert_eq!(p.calls[0].tool, "read_file");
    }

    #[test]
    fn array_of_calls() {
        let reply = "```tool_call\n[{\"tool\":\"a\"},{\"tool\":\"b\",\"args\":{\"x\":1}}]\n```";
        let p = parse_reply(reply);
        assert_eq!(p.calls.len(), 2);
    }

    #[test]
    fn xml_form() {
        let reply = "ok\n<tool_call>{\"tool\":\"list_dir\",\"args\":{}}</tool_call>";
        let p = parse_reply(reply);
        assert_eq!(p.calls.len(), 1);
        assert_eq!(p.text, "ok");
    }

    #[test]
    fn bad_json_in_explicit_block_is_reported() {
        let p = parse_reply("```tool_call\n{tool: read_file}\n```");
        assert!(p.calls.is_empty());
        assert_eq!(p.errors.len(), 1);
        assert!(!p.is_final());
    }

    #[test]
    fn unterminated_explicit_block_still_parses() {
        let p = parse_reply("```tool_call\n{\"tool\":\"git_diff\"}");
        assert_eq!(p.calls.len(), 1);
    }
}
