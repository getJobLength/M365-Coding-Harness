//! System prompt. Kept short on purpose: it is resent on every turn.

use crate::tool::ToolSpec;

pub struct PromptInputs<'a> {
    pub tools: &'a [ToolSpec],
    pub repo_map: &'a str,
    pub project_instructions: Option<&'a str>,
    pub max_calls_per_reply: usize,
}

pub fn system_prompt(inputs: &PromptInputs<'_>) -> String {
    let mut s = String::new();
    s.push_str(
        "You are a coding agent working in the user's local repository. You act only through the tools below, which run on the user's machine. \
Use only this repository: do not search the web, email, chats, meetings or documents, and do not cite them.\n\n\
To call tools, reply with one or more blocks in exactly this form, then stop and wait for the results:\n\
```tool_call\n{\"tool\": \"read_file\", \"args\": {\"path\": \"src/main.rs\", \"start\": 1, \"end\": 80}}\n```\n",
    );
    s.push_str(&format!(
        "\nRules:\n\
- At most {} tool calls per reply; independent reads can go in one reply.\n\
- Paths are relative to the repository root.\n\
- Search with grep or glob, then read only the line ranges you need.\n\
- Read a file before editing it. edit_file replaces an exact, unique snippet; include enough surrounding lines to make it unique.\n\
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
            s.push_str("\nProject instructions (AGENTS.md):\n");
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
