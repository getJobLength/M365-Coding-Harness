# Roadmap

Ordered by value: what saves the most time or friction in daily use comes first.
Each item ships as its own pull request, and the next one starts after the previous one has been reviewed.

The official Microsoft Graph Copilot Chat API needs a tenant admin to consent to an app registration, which
is not available to us, so every item stays on the Substrate ChatHub route the harness uses today.

| # | Feature | Status |
| --- | --- | --- |
| 1 | [Login that lasts](#1-login-that-lasts) | dropped |
| 2 | [Saved sessions and `/resume`](#2-saved-sessions-and-resume) | in review |
| 3 | [Smarter context](#3-smarter-context) | planned |
| 4 | [Better editing and `/undo`](#4-better-editing-and-undo) | planned |
| 5 | [Project rules file](#5-project-rules-file) | mostly done |
| 6 | [Headless mode for scripts](#6-headless-mode-for-scripts) | planned |
| 7 | [MCP support](#7-mcp-support) | planned |
| 8 | [Windows polish and releases](#8-windows-polish-and-releases) | blocked on the `workflow` scope |

## 1. Login that lasts

**Problem.** The Copilot token lasts about an hour. Today you copy it from DevTools, or keep a Copilot tab
open with the userscript and send a message there now and then.

**Tried and dropped (PR 7).** A browser profile owned by the harness, refreshed headless or off screen over
the Chrome DevTools Protocol, worked once on the ru.nl tenant and then was sent back to sign-in. The silent
sign-in does not hold up there, so this is parked. The paste and userscript logins stay as they are.

## 2. Saved sessions and `/resume`

Every session is saved with its repo, model and a title. `-c` continues the last one in this repo,
`--resume <id>` any one, `sessions` lists them, and `/resume` opens a picker in the full-screen UI.

## 3. Smarter context

- Rank files for each task (repo map plus `grep` on the words in the task) and include the best matches.
- Summarise old turns with Copilot instead of only cutting them, so long sessions stay under the limit.
- Show what was dropped in the context meter.

## 4. Better editing and `/undo`

- Let one edit call change several snippets in a file, approved as one diff.
- Snapshot touched files before each turn (git stash-style objects, or a copy when the folder is not a git
  repo) so `/undo` rolls back the last turn.
- `/diff` shows everything the session changed.

## 5. Project rules file

`AGENTS.md` in the repo root is already read and sent with every request. Still to do: also read
`CLAUDE.md` or `.github/copilot-instructions.md` when there is no `AGENTS.md`, read nested rule files for
the folder being edited, and show in the sidebar which rules file is in use.

## 6. Headless mode for scripts

`run --json` prints events as JSON lines, and `--allow` takes an allowlist of commands and paths that may run
without asking, so the harness can run in CI or from other tools. Anything outside the list still fails
instead of asking.

## 7. MCP support

Read MCP servers from the config (stdio first, then HTTP), list their tools to Copilot next to the built-in
ones, and route calls through the same approval cards.

## 8. Windows polish and releases

- Run CI on `windows-latest` as well as macOS and Linux.
- Build binaries on each tag and attach them to a GitHub Release; later a winget manifest.

Both need the GitHub `workflow` scope for the token that pushes workflow files.
