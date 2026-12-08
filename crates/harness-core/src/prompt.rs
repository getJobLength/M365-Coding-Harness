//! System prompt. Kept short on purpose: it is resent on every turn.

use crate::tool::ToolSpec;

pub struct PromptInputs<'a> {
    pub tools: &'a [ToolSpec],
    pub repo_map: &'a str,
    pub project_instructions: Option<&'a str>,
    /// File the project instructions came from, e.g. `AGENTS.md`.
    pub instructions_source: &'a str,
    pub max_calls_per_reply: usize,
}

pub fn system_prompt(inputs: &PromptInputs<'_>) -> String {
    let mut s = String::new();
    s.push_str(
        // Written in the user's voice on purpose: M365 Copilot refuses a
        // system-style "you are an agent with these tools" preamble ("those
        // tools are not available in this chat") but follows the same protocol
        // when the user explains their local program.
        "I'm running a small helper program on my own computer that lets you work on my local code repository. \
It reads your answer, performs each ```tool_call block you write on my machine, and pastes the results back to you in my next message. \
You don't need any built-in tools or plugins for this: just write the blocks as text. \
Please work only with this repository: don't search the web, email, chats, meetings or documents, and don't cite them.\n\n\
To use tools, reply with one or more blocks in exactly this form, then stop and wait for the results:\n\
```tool_call\n{\"tool\": \"read_file\", \"args\": {\"path\": \"src/main.rs\", \"start\": 1, \"end\": 80}}\n```\n",
    );
    s.push_str(&format!(
        "\nRules:\n\
- At most {} tool calls per reply; independent reads can go in one reply.\n\
- Paths are relative to the repository root.\n\
- Search with grep or glob, then read only the line ranges you need.\n\
- Read a file before editing it. edit_file replaces an exact, unique snippet; include enough surrounding lines to make it unique. For several changes to one file, send one edit_file call with an `edits` list.\n\
- Results arrive as <tool_result> blocks. Never invent results.\n\
- Be terse. No explanations unless asked.\n\
- When the task is done, reply with a short summary and no tool_call block.\n",
        inputs.max_calls_per_reply
    ));
    s.push_str("\nTools:\n");
    for t in inputs.tools {
        s.push_str(&format!("- {} {}: {}\n", t.name, t.args, t.description));
    }
    if let Some(instr) = inputs.project_instructions {
        let instr = instr.trim();
        if !instr.is_empty() {
            let source = match inputs.instructions_source.trim() {
                "" => "AGENTS.md",
                s => s,
            };
            s.push_str(&format!("\nProject instructions ({source}):\n"));
            s.push_str(instr);
            s.push('\n');
        }
    }
    if !inputs.repo_map.trim().is_empty() {
        s.push_str("\nRepository files (partial):\n");
        s.push_str(inputs.repo_map.trim_end());
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_instructions_with_their_source() {
        let s = system_prompt(&PromptInputs {
            tools: &[],
            repo_map: "",
            project_instructions: Some("use tabs"),
            instructions_source: "CLAUDE.md",
            max_calls_per_reply: 4,
        });
        assert!(
            s.contains("Project instructions (CLAUDE.md):\nuse tabs"),
            "{s}"
        );
    }
}
