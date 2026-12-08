# Roadmap

Ordered by value: what saves the most time or friction in daily use comes first.
Each item shipped as its own pull request.

The official Microsoft Graph Copilot Chat API needs a tenant admin to consent to an app registration, which
is not available to us, so every item stays on the Substrate ChatHub route the harness uses today.

| # | Feature | Status |
| --- | --- | --- |
| 1 | [Login that lasts](#1-login-that-lasts) | dropped |
| 2 | [Saved sessions and `/resume`](#2-saved-sessions-and-resume) | done in 1.0 (PR 8) |
| 3 | [Smarter context](#3-smarter-context) | done in 1.0 (PR 9) |
| 4 | [Better editing and `/undo`](#4-better-editing-and-undo) | done in 1.0 (PR 10) |
| 5 | [Project rules file](#5-project-rules-file) | done in 1.0 (PR 11) |
| 6 | [Headless mode for scripts](#6-headless-mode-for-scripts) | done in 1.0 (PR 12) |
| 7 | [MCP support](#7-mcp-support) | done in 1.0 (PR 13), stdio only |
| 8 | [Windows polish and releases](#8-windows-polish-and-releases) | done in 1.0 (PR 14) |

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

- Each request comes with the files that look relevant (repo search on the words in the request).
- Old steps are folded into notes that keep which files were read and changed, instead of being cut.
- The context meter shows how many steps were summarised.

## 4. Better editing and `/undo`

- One edit call can change several snippets in a file, approved as one diff.
- Files are snapshotted before Copilot changes them, so `/undo` rolls back the last request.
- `/diff` shows everything the session changed.

## 5. Project rules file

`AGENTS.md`, else `CLAUDE.md`, else `.github/copilot-instructions.md` is sent with every request. A folder's
own `AGENTS.md` or `CLAUDE.md` is added once Copilot works inside it, and the sidebar shows the rules file in use.

## 6. Headless mode for scripts

`run --json` prints events as JSON lines, and `--allow` takes an allowlist of commands, paths and MCP tools
that may run without asking, so the harness can run in CI or from other tools. Anything outside the list is
refused instead of asking.

## 7. MCP support

MCP servers from the config (stdio) list their tools to Copilot next to the built-in ones, and calls go
through the same approval cards. Still to do: HTTP servers.

## 8. Windows polish and releases

- CI runs on `windows-latest` as well as macOS and Linux.
- Each `v*` tag builds binaries and attaches them to a GitHub Release. Still to do: a winget manifest.

## Next

- MCP over HTTP.
- A winget manifest and a Homebrew tap.
- Signed binaries.
