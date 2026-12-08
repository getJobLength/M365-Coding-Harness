# M365-Coding-Harness

A fast terminal coding agent, written in Rust, that uses your **Microsoft 365 Copilot** licence as its model.
It reads, searches and edits your repository and runs commands on your Mac, Windows PC or Linux machine, while
Copilot does the thinking.

![The harness at work](docs/screenshots/2-working.png)

**What's in 1.0**

- A full-screen terminal UI with diff approval cards, a context meter and a model picker, plus a plain line mode.
- Saved sessions you can continue with `-c`, `--resume` or `/resume`.
- Relevant files suggested with every request, and long sessions folded into notes instead of cut off.
- `/undo` for Copilot's last request and `/diff` for the whole session; several edits to one file approved as one diff.
- Project rules from `AGENTS.md`, `CLAUDE.md` or `.github/copilot-instructions.md`, plus per-folder rules.
- Headless runs for scripts and CI: JSON-lines output and an allowlist instead of prompts.
- Tools from MCP servers next to the built-in ones.
- Ready-built binaries for Windows, macOS and Linux.

## Status and risks: read this first

There is no supported way to use M365 Copilot as a coding model without a tenant admin registering an app.
So this harness uses the **same private WebSocket the Copilot web app uses** (Substrate ChatHub), with a
short-lived session token from **your own** signed-in browser, like the
[M365 Copilot for VS Code](https://marketplace.visualstudio.com/items?itemName=m365-copilot-vscode.m365-copilot-vscode) extension.

- **Unofficial.** Microsoft does not document or support this endpoint. It can break with any web app update.
- **Policy.** This is very likely outside your employer's IT or acceptable-use rules and Microsoft's terms.
  Your data stays in your tenant, as in the browser, but it is your call and your account.
- **Human in the loop.** In a normal session every file write, shell command and MCP tool call asks first.
  Edits can be auto-approved per session; shell commands never are. Headless runs never ask: they only do
  what you list with `--allow` and refuse everything else.
- **Tokens** last about 60 to 75 minutes. They are stored in an owner-only file (macOS:
  `~/Library/Application Support/m365-coding-harness/secrets`, mode 0600; Windows:
  `%APPDATA%\m365-coding-harness\data\secrets`) and never logged. Set `use_keychain = true` to use the macOS
  Keychain instead; macOS then asks for your Keychain password after every reinstall.

The wire format in `crates/harness-substrate` was worked out from the web app and has been verified against a
real tenant (a chat streams a reply; an agent task edits files and runs commands with approvals). Tenants
differ, so if yours answers with an error, see [Troubleshooting](#troubleshooting).

## Install

### From a release

Each [release](https://github.com/getJobLength/M365-Coding-Harness/releases) has ready-built binaries:

| System | File |
| --- | --- |
| Windows (x64) | `m365-coding-harness-<version>-x86_64-pc-windows-msvc.zip` |
| macOS (Apple silicon) | `m365-coding-harness-<version>-aarch64-apple-darwin.tar.gz` |
| macOS (Intel) | `m365-coding-harness-<version>-x86_64-apple-darwin.tar.gz` |
| Linux (x64) | `m365-coding-harness-<version>-x86_64-unknown-linux-gnu.tar.gz` |

Unpack it and put `m365-coding-harness` (`.exe` on Windows) somewhere on your `PATH`. The archive also has
the README and the browser userscript. The binaries are not signed: on macOS run
`xattr -d com.apple.quarantine m365-coding-harness` once, and on Windows choose **More info → Run anyway** if
SmartScreen asks.

### From source (macOS, Linux)

```sh
curl https://sh.rustup.rs -sSf | sh          # if you don't have Rust yet
git clone https://github.com/getJobLength/M365-Coding-Harness
cd M365-Coding-Harness
cargo install --path crates/m365-coding-harness
```

Optional shorter name: `alias m365=m365-coding-harness` in your `~/.zshrc` or `~/.bashrc`.

### From source (Windows)

You need the Visual Studio Build Tools with **Desktop development with C++** and Rust from
[rustup.rs](https://rustup.rs) (`rustup-init.exe`, default MSVC toolchain). Then, in PowerShell:

```powershell
git clone https://github.com/getJobLength/M365-Coding-Harness
cd M365-Coding-Harness
cargo install --path crates/m365-coding-harness
```

### Windows notes

`run_shell` and `!command` use Windows PowerShell 5.1 (Copilot is told so), the token is kept in
`%APPDATA%\m365-coding-harness\data\secrets`, the clipboard is read with `Get-Clipboard`, and Windows Terminal
is recommended for the full-screen UI. MCP servers started with `npx` are found as `npx.cmd`.

## Log in

You need a token from the Copilot web app. Pick one:

**A. Paste once (simplest)**

1. Open <https://m365.cloud.microsoft/chat> in Chrome or Edge and sign in.
2. Open DevTools (`⌥⌘I` on macOS, `F12` on Windows) → **Network** → filter `chathub`.
3. Send any message in Copilot, click the `chathub` request, and copy its **Request URL**.
4. Run `m365-coding-harness login --clipboard` to read it from the clipboard, or `m365-coding-harness login` and paste it.
   In PowerShell, `Get-Clipboard | m365-coding-harness login` works too.

Repeat when the token expires (`m365-coding-harness status` shows how long it has left).

**B. Userscript (keeps the token fresh)**

1. Install [Tampermonkey](https://www.tampermonkey.net/) and add `browser/m365-harness-token.user.js`.
2. Run `m365-coding-harness login --listen` and copy the pairing key it prints.
3. In the Copilot tab, Tampermonkey menu → **Set pairing key** → paste. Send any message in Copilot.

While a session is open, the harness keeps listening on `127.0.0.1:51828`, so every new Copilot message in
the browser hands it a fresh token. The listener only accepts requests carrying your pairing key.

## Use

```sh
m365-coding-harness                       # full-screen session in the current repo
m365-coding-harness run "add a --verbose flag to the CLI"
m365-coding-harness --cwd ~/code/app      # work in another repo
m365-coding-harness --yes-edits           # apply edits without asking (commands still ask)
m365-coding-harness --theme paper         # light theme (default: aurora)
m365-coding-harness --plain               # simple line prompt instead of the full-screen UI
m365-coding-harness -m gpt-6              # pick a model (see "Switching models")
m365-coding-harness -c                    # continue the last session in this repo
m365-coding-harness --resume 1796769869-14be   # continue a session by id (see `sessions`)
m365-coding-harness sessions [--all]      # saved sessions, newest first
m365-coding-harness status | logout | config | models
```

### Sessions

Every session is saved with its repo, model and a title taken from your first request. `-c` continues the
last one in the current repo, `--resume <id>` (or `-r <id>`) any one, and `sessions` lists them (`--all`
includes other repos). In the full-screen UI `/resume` opens a picker; in the line prompt `/resume` lists
them and `/resume <id>` continues one. `run` prints the id of the session it saved, so a script can continue it.

### The interface

The full-screen UI has the conversation on the left and a sidebar with the session (repo, branch, rules
file), a context meter, your Copilot token's time left and the files changed so far. Tool calls show as
compact lines with their result, and every edit opens as a diff card you answer with one key.

| Approving an edit | Light theme with the command list |
| --- | --- |
| ![Approval card](docs/screenshots/3-approve.png) | ![Paper theme](docs/screenshots/4-paper.png) |

| Key | Action |
| --- | --- |
| `enter` | send |
| `shift+enter`, `alt+enter`, `ctrl+j` | new line |
| `esc` | stop Copilot (or close the command list) |
| `ctrl+c` | stop, clear the input, or quit when empty |
| `ctrl+p` or `/` | commands: `/new`, `/clear`, `/resume`, `/undo`, `/diff`, `/models`, `/tokens`, `/status`, `/sidebar`, `/theme`, `/help`, `/exit` |
| `f2` | switch to the next model |
| `!command` | run a shell command yourself; the output stays out of Copilot's context |
| `ctrl+b` | toggle the sidebar |
| `pgup` / `pgdn`, mouse wheel, `end` | scroll, then jump back to the latest output |
| `↑` / `↓` | input history |
| `y` / `n` / `a` / `r` | in an approval card: apply, decline, apply all edits this session, decline with a reason |

Mouse scrolling captures the mouse. To select text, hold `⌥ Option` (iTerm2) or `fn` (Terminal.app) while
dragging, or `Shift` in Windows Terminal.

The line prompt (`--plain`, or when stdin is not a terminal) has `/reset`, `/resume`, `/undo`, `/diff`,
`/tokens`, `/status`, `/model` and `/exit`.

### Tools Copilot can use

| Tool | What it does | Asks first |
| --- | --- | --- |
| `read_file` | Read a file with line numbers, by line range | no |
| `list_dir`, `glob` | Browse and find files (respects `.gitignore`) | no |
| `grep` | Regex search with capped results | no |
| `edit_file` | Replace an exact, unique snippet, or several in one file at once (`edits`); shows one diff | yes |
| `write_file` | Create or overwrite a file; shows a diff | yes |
| `run_shell` | Run a command in the repo root, output trimmed | always |
| `git_status`, `git_diff` | Read-only git | no |
| `<server>.<tool>` | A tool from an [MCP server](#mcp-servers) | yes, unless trusted |

Paths are confined to the repository, including through symlinks.

### Undo and diff

`/undo` puts back the files Copilot changed in its last request (and tells Copilot), one request at a time.
A file you changed yourself afterwards is left alone. Changes made by shell commands are not undone.
`/diff` shows everything Copilot changed this session as one diff.

## Project rules

The harness reads the first of these files at the repo root and adds it to every request:

1. `AGENTS.md`
2. `CLAUDE.md`
3. `.github/copilot-instructions.md`

So a repo already set up for another coding agent works as is. The sidebar shows which file is in use
(`rules: AGENTS.md`).

A folder can have its own `AGENTS.md` (or `CLAUDE.md`) with rules for the code inside it, such as
`web/AGENTS.md` saying "use pnpm". These are added only once Copilot reads, edits or lists something in that
folder, so they cost nothing until they matter. You'll see a line like `following web/AGENTS.md` when one is
picked up; it then stays in the prompt until `/new` or `/resume`. Each file is cut at `agents_md_max_chars`
(default 4000).

## How it uses context

Copilot gets the whole conversation on every turn and has no prompt caching, so the harness is frugal:

- With each request it searches the repo for the request's words (names, paths, identifiers) and tells
  Copilot which files look relevant (`relevant_files`, default 6; `0` turns it off), so it starts in the right place.
- Every tool output is capped (lines, matches, bytes); shell output keeps head and tail.
- Edits are sent as small search/replace snippets, never whole files.
- An unchanged file range that is still in context is not sent again.
- Over budget, old tool outputs shrink to one-line stubs first, then the oldest steps are folded into notes
  that keep which files were read and changed. The sidebar shows how many steps were summarised.
- The system prompt is short: the tools, a size-capped file list and your project rules.

Tune `max_input_tokens` in the config once you know your tenant's real limit.

## Switching models

M365 Copilot offers different models per tenant (for example Auto, Quick response, Think deeper, a GPT model,
and Claude when your admin has enabled it). Microsoft does not document how the web app tells Copilot which one
to use, and it changes often, so the harness **learns** models from your browser instead of hard-coding them:

1. Install the userscript (version 0.2 or later) and keep it paired.
2. Run `m365-coding-harness models learn gpt-6` (or type `/models learn gpt-6` in the app).
3. In the Copilot web app, pick that model in its model picker and send any message.
4. Repeat for at least one more model. With two or more learned, the fields that differ between them
   become the switch the harness sends.

The userscript deletes your message text before sending the request to 127.0.0.1, and the harness drops ids
and timestamps as well; only the request settings are stored, in `models.json` next to the config.

| Where | How |
| --- | --- |
| Full-screen UI | `/models` opens the picker (`↑↓`, `enter`, `l` to learn a new one), `f2` cycles, `/model <name>` |
| CLI | `models` lists, `models use <name>`, `models forget <name>`, `--model <name>` / `-m` for one run |
| Line prompt | `/model` lists, `/model <name>` switches |

The current model shows in the status bar and the sidebar, and is remembered for the next session. `default`
sends no override, so Copilot uses whatever it would pick. You can also write a model by hand:

```toml
model = "think-deeper"        # starting model when none was picked yet

[[models]]
name = "think-deeper"
description = "reasoning mode"
patch = { optionsSets = ["deep_reasoning"] }   # merged into each chat request; field names are examples
```

![Model picker](docs/screenshots/5-models.png)

## Headless mode for scripts and CI

`run` never asks when you pass `--json` or `--allow`, or when stdin is not a terminal (a pipe, a CI job).
Actions on the allowlist go ahead; anything else is refused and Copilot is told so, instead of the run
hanging on a prompt. The exit code is 0 when the task finished and 1 otherwise.

```sh
m365-coding-harness run --json \
  --allow "run:cargo test" --allow "run:cargo clippy" \
  --allow "edit:src/**" --allow "edit:tests/**" \
  "make the failing test in tests/parser.rs pass"
```

| Entry | Allows |
| --- | --- |
| `run:<command prefix>` | Commands starting with these whole words: `run:cargo test` allows `cargo test -p core`, not `cargo testx` |
| `edit:<path glob>` | Edits to matching files, relative to the repo root, e.g. `edit:src/**` |
| `tool:<server>.<tool>` | One MCP tool; `tool:<server>.*` allows every tool of that server |

A command with `;`, `&`, `|`, `` ` ``, `$(`, `>` or `<` never matches a prefix, so a listed command can't be
chained into another one. `--yes-edits` allows every edit. You can also list entries under `allow = [...]`
in the config; they are added to `--allow` for headless runs.

With `--json`, stdout carries one JSON object per line:

| `type` | fields |
| --- | --- |
| `text` | `text`: Copilot's reply text, streamed, without tool-call blocks |
| `tool_start` | `tool`, `args` |
| `tool_end` | `tool`, `ok`, `output` (capped like any tool output) |
| `approval` | `tool`, `summary`, `allowed` |
| `notice` | `message` (retries, context compaction, …) |
| `done` | `ok: true`, `answer`: the final reply |
| `error` | `ok: false`, `message` |

Once the task has started, the last line is always `done` or `error`. Setup problems (not logged in, a bad
allow entry) and the saved session id go to stderr.

## MCP servers

Tools from [MCP](https://modelcontextprotocol.io) servers are offered to Copilot next to the built-in
ones, named `<server>.<tool>`. Add stdio servers to the config:

```toml
[mcp_servers.github]
command = "npx"                       # on Windows `npx` is found as npx.cmd
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "..." }
tools = ["get_issue", "search_code"]  # optional: only list these (default: all, at most 40)
auto_approve = ["get_issue"]          # optional: run these without asking; "*" trusts the whole server
timeout_secs = 60                     # startup and per call
# enabled = false                     # keep the entry but don't start it
```

Servers start with the session, in the repo root, and stop when it ends. A line per server says how
many tools it added, or why it did not start; a server that fails doesn't stop the session. Every call
asks first, like a shell command, showing the tool and its arguments, unless the tool is in
`auto_approve` (in headless runs: unless it is allowed with `tool:`). Results are capped like any tool
output. Each tool adds a line to the system prompt, which is resent every turn, so use `tools` to keep busy
servers small. `config` hides `env` values when it prints settings. HTTP servers are not supported yet.

## Configuration

`m365-coding-harness config` prints the path (macOS
`~/Library/Application Support/m365-coding-harness/config.toml`, Windows
`%APPDATA%\m365-coding-harness\config\config.toml`, Linux `~/.config/m365-coding-harness/config.toml`)
and the effective settings. Every key is optional; these are the defaults:

```toml
max_input_tokens = 24000     # estimated tokens per request (system prompt + conversation)
keep_recent_steps = 2        # recent steps never shortened when compacting
max_steps = 25               # model round trips per task
max_calls_per_reply = 6
repo_map_entries = 200       # files listed in the system prompt
relevant_files = 6           # files suggested with each request; 0 turns it off
agents_md_max_chars = 4000   # cap per project or folder rules file
auto_approve_edits = false
allow = []                   # headless `run` only, e.g. ["run:cargo test", "edit:src/**"]
read_max_lines = 300
max_output_bytes = 24000     # cap on any one tool result
shell_timeout_secs = 120
listener_port = 51828        # userscript token listener on 127.0.0.1
use_keychain = false         # macOS: keep the token in the Keychain
theme = "aurora"             # or "paper"
model = "default"

[substrate]
source = "officeweb"
options_sets = []            # copy from captured frames if needed
idle_timeout_secs = 120
[substrate.extra_arguments]  # merged into the chat invocation

# [[models]] and [mcp_servers.<name>]: see "Switching models" and "MCP servers".
```

## Troubleshooting

### Copilot answers `InvalidRequest`

Your tenant expects fields the harness does not send by default. Give it the web app's own request once:

- **With the userscript (0.2+)**: keep the harness open and send any message in the Copilot web app. The harness
  copies the request format automatically and says so.
- **Without it**: in the web app open DevTools → **Network** → `chathub` → **Messages**, send a message, click the
  long sent (green) message that contains `"target":"chat"`, right-click → **Copy message**, then run
  `m365-coding-harness capture --clipboard`.

Your message text, ids and timestamps are removed before it is saved (in `models.json`); every request then uses
that format with your prompt in it.

### Checking the protocol on a new tenant

1. Log in (option A), then run `m365-coding-harness --trace-frames frames.log run "say hi"`.
2. If it fails or the reply is empty, open `frames.log` (frames only; the token and URL are never written)
   and compare with the `chathub` frames in your browser's DevTools (**Network → chathub → Messages**).
3. Adjust `[substrate]` in the config (`source`, `options_sets`, `extra_arguments`) to match what the browser
   sends, or open an issue with redacted frames.
4. Find your real message-size limit by raising `max_input_tokens` until requests start failing, then back off.

## Development

```
crates/harness-core        agent loop, tool-call protocol, context budget, undo journal, backend trait, mock backend
crates/harness-tools       file/search/edit/shell/git tools, project rules, relevant files, allowlist, MCP client
crates/harness-substrate   Substrate ChatHub backend, credentials, secret store, localhost token listener
crates/m365-coding-harness the CLI, full-screen UI, line prompt, sessions and headless mode
browser/                   Tampermonkey userscript that forwards the token
```

```sh
cargo fmt --all && cargo clippy --all-targets -- -D warnings && cargo test --all
cargo run -p harness-substrate --example fake_hub   # offline stand-in for Copilot
SHOTS_DIR=/tmp/shots cargo test -p m365-coding-harness shots -- --ignored   # UI scenes as HTML
```

The fake hub prints a URL to paste into `login`; the harness then runs a full tool-call round trip
against it, no Microsoft account needed. CI runs on macOS, Linux and Windows. Pushing a `v*` tag builds the
release binaries and attaches them to a draft GitHub Release. See [ROADMAP.md](ROADMAP.md) for what's done
and what's next.
