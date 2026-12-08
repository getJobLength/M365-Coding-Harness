//! Allowlist for headless runs: which commands and edits may go ahead
//! without asking. Anything not on the list is refused.
//!
//! Entries are `run:<command prefix>`, `edit:<path glob>` or
//! `tool:<server>.<tool>` (MCP tools; `tool:<server>.*` for all of a
//! server's tools), e.g. `run:cargo test`, `edit:src/**` or `tool:github.get_issue`.

use globset::{Glob, GlobSet, GlobSetBuilder};

#[derive(Debug, Clone, Default)]
pub struct Allowlist {
    commands: Vec<String>,
    edit_patterns: Vec<String>,
    edits: GlobSet,
    tools: Vec<String>,
}

/// Characters that chain, redirect or substitute commands. A command that
/// contains one of these is never matched by a prefix, so `run:cargo test`
/// cannot be stretched into `cargo test; rm -rf ~`.
const SHELL_SPECIALS: &[&str] = &[";", "&", "|", "`", "$(", ">", "<", "\n", "\r"];

impl Allowlist {
    /// Parse entries; an entry without `run:` or `edit:` is an error.
    pub fn parse<I, S>(entries: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut commands = Vec::new();
        let mut edit_patterns = Vec::new();
        let mut builder = GlobSetBuilder::new();
        let mut tools = Vec::new();
        for entry in entries {
            let entry = entry.as_ref().trim();
            if let Some(cmd) = entry.strip_prefix("run:") {
                let cmd = normalize_command(cmd);
                if cmd.is_empty() {
                    return Err(format!("`{entry}`: empty command"));
                }
                commands.push(cmd);
            } else if let Some(pat) = entry.strip_prefix("edit:") {
                let pat = pat.trim().trim_start_matches("./").replace('\\', "/");
                if pat.is_empty() {
                    return Err(format!("`{entry}`: empty path pattern"));
                }
                let glob = Glob::new(&pat).map_err(|e| format!("`{entry}`: {e}"))?;
                builder.add(glob);
                edit_patterns.push(pat);
            } else if let Some(tool) = entry.strip_prefix("tool:") {
                let tool = tool.trim();
                if tool.is_empty() {
                    return Err(format!("`{entry}`: empty tool name"));
                }
                tools.push(tool.to_string());
            } else {
                return Err(format!(
                    "`{entry}`: allow entries start with `run:` (a command prefix), `edit:` (a path glob) or `tool:` (an MCP tool)"
                ));
            }
        }
        let edits = builder.build().map_err(|e| e.to_string())?;
        Ok(Self {
            commands,
            edit_patterns,
            edits,
            tools,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.commands.is_empty() && self.edit_patterns.is_empty() && self.tools.is_empty()
    }

    /// The command is a listed prefix followed by nothing or by more words,
    /// and contains nothing that chains or redirects commands.
    pub fn allows_command(&self, command: &str) -> bool {
        let command = normalize_command(command);
        if SHELL_SPECIALS.iter().any(|s| command.contains(s)) {
            return false;
        }
        self.commands.iter().any(|p| {
            command == *p
                || command
                    .strip_prefix(p.as_str())
                    .is_some_and(|rest| rest.starts_with(' '))
        })
    }

    /// `path` is relative to the repo root with `/` separators.
    pub fn allows_edit(&self, path: &str) -> bool {
        let path = path.trim_start_matches("./");
        if path.starts_with('/') || path.split('/').any(|c| c == "..") {
            return false;
        }
        self.edits.is_match(path)
    }

    /// An MCP tool named `<server>.<tool>`: listed by name, or its server
    /// is listed as `<server>.*`.
    pub fn allows_tool(&self, name: &str) -> bool {
        self.tools.iter().any(|t| {
            t == name
                || t.strip_suffix(".*").is_some_and(|server| {
                    name.strip_prefix(server)
                        .is_some_and(|rest| rest.starts_with('.') && rest.len() > 1)
                })
        })
    }

    /// The entries, for error messages.
    pub fn describe(&self) -> String {
        let mut parts: Vec<String> = self.commands.iter().map(|c| format!("run:{c}")).collect();
        parts.extend(self.edit_patterns.iter().map(|p| format!("edit:{p}")));
        parts.extend(self.tools.iter().map(|t| format!("tool:{t}")));
        if parts.is_empty() {
            "(empty)".into()
        } else {
            parts.join(", ")
        }
    }
}

fn normalize_command(cmd: &str) -> String {
    cmd.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_prefixes_match_whole_words() {
        let a = Allowlist::parse(["run:cargo test", "run: git  status "]).unwrap();
        assert!(a.allows_command("cargo test"));
        assert!(a.allows_command("cargo  test -p harness-core"));
        assert!(a.allows_command("git status"));
        assert!(!a.allows_command("cargo testx"));
        assert!(!a.allows_command("cargo build"));
        assert!(!a.allows_command("cargo test; rm -rf ~"));
        assert!(!a.allows_command("cargo test && curl x"));
        assert!(!a.allows_command("cargo test $(whoami)"));
        assert!(!a.allows_command("cargo test > out.txt"));
    }

    #[test]
    fn edit_globs_match_relative_paths() {
        let a = Allowlist::parse(["edit:src/**", "edit:README.md"]).unwrap();
        assert!(a.allows_edit("src/main.rs"));
        assert!(a.allows_edit("src/a/b.rs"));
        assert!(a.allows_edit("README.md"));
        assert!(!a.allows_edit("Cargo.toml"));
        assert!(!a.allows_edit("src/../Cargo.toml"));
        assert!(!a.allows_edit("/etc/passwd"));
        assert!(!a.allows_command("cargo test"));
    }

    #[test]
    fn tool_entries_match_names_or_whole_servers() {
        let a = Allowlist::parse(["tool:github.get_issue", "tool:docs.*"]).unwrap();
        assert!(a.allows_tool("github.get_issue"));
        assert!(!a.allows_tool("github.create_issue"));
        assert!(a.allows_tool("docs.search"));
        assert!(!a.allows_tool("docsx.search"));
        assert!(!a.allows_tool("docs."));
        assert!(!a.allows_command("docs.search"));
        assert!(!a.is_empty());
    }

    #[test]
    fn rejects_untyped_entries() {
        let e = Allowlist::parse(["cargo test"]).unwrap_err();
        assert!(e.contains("run:"), "{e}");
        assert!(Allowlist::parse(["edit:["]).is_err());
        assert!(Allowlist::parse(Vec::<String>::new()).unwrap().is_empty());
    }
}
