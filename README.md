# BlobTerm

A Linux terminal built for the copy‑paste workflow with AI assistants.
Every command you run becomes an **amber input blob**, and everything it prints
becomes a **cyan output blob** with its exit code, working directory and
timing. Multi-line scripts pasted from a chat run as one unit, and every blob
can be copied, re-run, edited or saved with one click. Local AI agents
(OpenCode) can run their own **violet blobs** in a sandbox, and you watch
them live.

<img src="assets/blobterm.png" width="128" alt="BlobTerm icon">

## Features

- **Blob feed**: input and output cards with cwd, timestamp, ✓/✗ exit badge
  and duration. Output keeps its ANSI colors (16/256/truecolor) and handles
  `\r` progress bars.
- **Paste-safe execution**: multi-line or large blobs are written to a private
  temp script and run with `source`, so `cd`/`export` still affect your shell.
  If a blob contains `exit` or `set -e`, it runs in a child `bash`/`zsh`
  instead, so it can't kill your session.
- **Real shell integration**: runs your own bash or zsh (your rc files load
  as usual) with OSC 133 prompt marks. The marks carry a per-session secret, so
  program output (for example `cat` of a malicious file) can't fake "command
  finished" or a directory change. Works alongside bash-preexec, starship and
  powerlevel10k. If a prompt theme still breaks it, BlobTerm warns you and keeps
  working without blob splitting.
- **Interactive programs**: while a command is running, the input box sends
  lines to its stdin (`read`, `python` REPL, `sudo` prompts…).
- **Full-screen programs** (vim, less, htop, nano) switch automatically to a
  raw terminal view backed by the [`pyte`](https://github.com/selectel/pyte)
  VT100 emulator.
- **Persistent history**: Up/Down recall commands from earlier sessions too.
  History is kept in a small gzip file, `~/.local/state/blobterm/history.jsonl.gz`
  (override with `$BLOBTERM_HISTFILE`), capped at the last 5,000 commands
  (about 100 KB). The file is private (`0600`), commands over 100 KB are
  skipped, and, as in bash, **commands starting with a space aren't saved**.
  `blobterm --clear-history` (or `python main.py --clear-history`) erases it.
- **Your own colors**: **🎨 Colors** lets you pick every color, both the blob
  colors (yours, AI, output, backgrounds, badges) and the 16 ANSI colors programs
  use in their output. Changes apply immediately. Only the colors you change are
  saved, in `~/.config/blobterm/colors.json` (override with `$BLOBTERM_COLORS`).
  You can also edit that file by hand, for example
  `{"output": "#00ff88", "ansi": [null, "#ff5555"]}`. Delete it, or press
  *Reset to defaults*, to go back to the built-in Midnight violet/amber scheme.
- **Crash recovery**: if the shell exits, a banner offers a one-click restart.
  Running a command also restarts it.

## AI agents (OpenCode)

BlobTerm includes an [MCP](https://modelcontextprotocol.io/) server, so an
OpenCode agent can run commands in BlobTerm and read back their output.

```bash
blobterm --setup-opencode     # or: BlobTerm-x86_64.AppImage --setup-opencode
```

This adds a `blobterm` server to `~/.config/opencode/opencode.json` (the old
file is backed up as `opencode.json.blobterm-backup`). It also adds a
**`blobterm` agent** that starts from "deny everything". It may only use
BlobTerm and ask you questions: no own shell, no edits, no file reading on
the host (it uses `cat` inside the sandbox), no subagents, no other MCP
servers, no web. Everything it does goes through
BlobTerm. Restart OpenCode, keep BlobTerm running, and pick the agent with Tab.
(Other agents can call the BlobTerm tools too, but they keep their own
unsandboxed shell.)

**Rules the AI can't break.** The kernel enforces them with
[bubblewrap](https://github.com/containers/bubblewrap) (`sudo apt install
bubblewrap`); they are not instructions the AI is asked to follow:

- The **work directory** is the folder OpenCode runs in. It is the only folder
  of yours the AI can see or write. `~/.ssh`, `~/.config`, browser profiles and
  your other projects don't exist inside the sandbox, and `/usr` and `/etc` are
  read-only. A work directory must be a project folder inside your home. Your
  home itself, hidden folders (`~/.config`, `~/.ssh` …), anything outside home
  (`/tmp`, `/mnt` …) and folders nested inside another AI's work directory are
  refused. The folder is checked again every time the sandboxed shell
  restarts.
- **No network** until you tick **🌐 Network** for that session. Ticking it
  restarts the AI's shell. Install **passt** (`sudo apt install passt`) so
  that "network on" means *internet only*. The AI gets its own network through
  `pasta`, and a firewall inside it (nftables, which the AI can't change)
  blocks your LAN (router, NAS, printers), this computer's own addresses,
  localhost, the X display and D-Bus. DNS still works. Without passt, BlobTerm
  warns you first and then has to share your computer's network.
- **Git is read-only for the AI**: `git status`, `diff` and `log` work, but
  commits are yours. The whole `.git` folder is locked, so the AI can't plant
  hooks or `core.fsmonitor`, which would run *outside* the sandbox the next
  time you (or your prompt) run git there.
- **OpenCode's project config is locked too:** `.opencode/`, `opencode.json`
  and `opencode.jsonc` are read-only for the AI. OpenCode loads them outside
  the sandbox, so they could otherwise add MCP servers or loosen permissions.
  Where these (or `.git`) don't exist, BlobTerm puts empty placeholders there
  during the session (an empty folder, or `{}`) and removes them afterwards.
- Also read-only, if they already exist anywhere in the work dir:
  - nested git repos and OpenCode configs;
  - hook setups (`.husky`, `.pre-commit-config.yaml`, `lefthook.yml`, a
    `core.hooksPath` folder);
  - `AGENTS.md` / `CLAUDE.md`, which your other, unsandboxed OpenCode agents
    read;
  - `.envrc`, `.vscode` and `.idea`.
- These locks are mounts that hold for the sandbox's whole life, so background
  jobs can't get around them. If one of these files is replaced on your side
  (an editor's save, `git checkout`, `git clean`), BlobTerm restarts the AI's
  sandbox right away so it's locked again, and tells you. If the AI *creates*
  such a file or repo, BlobTerm shows a warning (checked after each command,
  every 15 s, and when the session ends). Look at it before using git or
  OpenCode there.
- **Known limitation:** a read-only lock covers the file that was there when
  the sandbox started. If you replace a locked file *in the project root*
  while an AI session runs (an editor's save, `git checkout`/`pull` touching
  `opencode.json`, `AGENTS.md`, `.envrc` …), BlobTerm restarts the sandbox
  within milliseconds to lock the new file. An AI that is deliberately racing
  in the background can still write to it in that instant. The warning always
  appears: when it does, re-check the file's contents before git or OpenCode
  use it. Locked folders such as `.git` and `.opencode/` aren't affected,
  because their lock stays in place.
- The sandbox, including its network helper, dies with BlobTerm even if
  BlobTerm crashes. Programs the AI starts listening on a port aren't
  reachable from your computer or your network. More generally, treat what an
  AI writes (scripts, Makefiles, `package.json` scripts) as untrusted until
  you've read it.
- No access to your display, D-Bus or ssh-agent, and a minimal environment, so
  API keys in BlobTerm's environment aren't passed on.
- The first time an AI asks for a folder, BlobTerm asks you to **Allow** or
  **Deny** it, or to pick a different one. "Always allow" remembers the folder
  in `~/.config/blobterm/ai-workdirs.json`.

**Two modes, switched automatically.** The mode bar shows **👤 You** and one
**🤖** button per connected AI (each OpenCode session gets its own sandboxed
shell). When an AI runs a command, BlobTerm shows that AI's feed. As soon as
you type, you're back in your own terminal. The input box always runs commands
in *your* shell and always has *your* history. AI cards have no ▶ Run or
✎ Edit button, so AI-written text is never one click away from running
unsandboxed. In an AI's view, Ctrl+C interrupts the AI's command.

**Separate histories.** Your commands go to `history.jsonl.gz`. AI commands go
to `ai-history.jsonl.gz` in the same folder (override with
`$BLOBTERM_AI_HISTFILE`), each with **who ran it** (agent · model), the
client, and the work directory. **📜 AI history** lists them (every AI command,
including ones that start with a space). An AI can read back
only its own blobs, never yours.

Tools the agent gets: `run` (command or multi-line script, returns the exit code
and output), `wait` (long commands), `write_file`, `read_blobs`, `read_blob`
(paged full output), `status` and `interrupt`. In the AI header you can
**⏹ Interrupt** a command or **✕ End session**. After you end a session, the
agent is told so, and it has to be approved again (even in a remembered folder)
before it can run anything.

To set it up by hand (for example a project `opencode.jsonc`):

```jsonc
{ "mcp": { "servers": { "blobterm": {
    "type": "local", "command": ["/path/to/BlobTerm-x86_64.AppImage", "--mcp"],
    "protocol": "legacy", "codemode": false } } } }
```

## Keyboard

| Key | Action |
| --- | --- |
| Enter / Shift+Enter | run / newline in the input box |
| Up / Down | command history, including past sessions (on the first / last line) |
| 📋 Paste button | paste the clipboard into the input box (same as Ctrl+V) |
| Ctrl+C | copy the selection, otherwise interrupt the running command (clears the input when idle) |
| Ctrl+Shift+C | copy the selection |
| Ctrl+B | save the clipboard to a file in the cwd and insert its name |
| Ctrl+D | send EOF (when the input is empty) |
| Ctrl+L | clear the feed (the `clear` command does too) |
| Ctrl+Z | suspend the running command |
| Shift+click ▶ Run | load a previous command into the input instead of running it |

## Firefox extension: Send to BlobTerm

The extension in `firefox-extension/` adds **📥 Load in BlobTerm** and
**▶ Run in BlobTerm** buttons above every code block (ChatGPT, Claude, Gemini,
GitHub, docs…). It also adds three right-click items for selected text:
*Load into BlobTerm Input*, *Run in BlobTerm (asks first)* and
*Save Blob to File in BlobTerm*.

It talks to BlobTerm over a local-only bridge at `http://127.0.0.1:47321`,
which starts automatically with BlobTerm. If BlobTerm isn't running, the
button shows **✗ BlobTerm closed**.

**Install (temporary, any Firefox):**

1. Open `about:debugging#/runtime/this-firefox`.
2. Click **Load Temporary Add-on…** and pick `firefox-extension/manifest.json`
   (or `dist/send-to-blobterm.xpi`).
3. It stays loaded until Firefox restarts.

**Install permanently:** release Firefox only installs add-ons signed by
Mozilla. Either sign `send-to-blobterm.xpi` through
[addons.mozilla.org](https://addons.mozilla.org/developers/) (an unlisted add-on
is enough), or use Firefox Developer Edition / Nightly with
`xpinstall.signatures.required = false` in `about:config`, then open the
`.xpi` file with Firefox.

**Pair it (once):** the extension's settings page opens after install. You can
also reach it from its toolbar button or *Add-ons → Send to BlobTerm →
Preferences*.

1. In BlobTerm, click **🦊 Pair Firefox** and copy the pairing code.
2. Paste it into the extension's settings page and click **Save & test**.
3. Click **Grant permissions** if Firefox hasn't granted access to pages yet.

### Security model

- **Pairing:** only the paired extension can talk to BlobTerm. The pairing code
  is stored in `~/.config/blobterm/bridge-token`, which only you can read, and
  it never travels over the network. The extension first asks BlobTerm to prove
  it knows the code, so another program squatting on the port learns nothing.
  Every request is then signed with the code, with a timestamp and replay
  protection. This blocks web pages, other browser extensions, other users on
  the machine, and sandboxed apps sharing the network.
- **Run always asks:** BlobTerm shows a confirmation with the exact text, with
  hidden control and right-to-left characters made visible. This matters because
  a web page decides what's inside a code block, and text can be hidden with CSS
  or swapped at the moment you click. Pressing Enter loads the text into the
  input box instead of running it.
- **Load cleans the text:** hidden control and bidi characters are stripped,
  and pasting into the input box does the same.
- **Page access is limited:** the bridge also checks the `Host` header (DNS
  rebinding) and the `Origin`, and injected buttons ignore clicks generated by
  page scripts.

Bridge API (for your own tools). Requests must be signed with the pairing code:

```python
import hashlib, hmac, json, pathlib, time, urllib.request
token = (pathlib.Path.home() / ".config/blobterm/bridge-token").read_text().strip()
body = json.dumps({"code": "echo hi", "action": "load"}).encode()  # load | run | save_file
ts = str(int(time.time()))
sig = hmac.new(token.encode(), b"blobterm-send:" + ts.encode() + b":" + body, hashlib.sha256).hexdigest()
req = urllib.request.Request("http://127.0.0.1:47321/send", data=body, headers={
    "Content-Type": "application/json", "X-BlobTerm-Client": "script",
    "X-BlobTerm-Time": ts, "X-BlobTerm-Signature": sig})
print(urllib.request.urlopen(req).read())
```

## Run from source

```bash
python3 -m venv .venv
.venv/bin/pip install -r requirements.txt
.venv/bin/python main.py [--shell /bin/zsh] [--cwd ~/project]
```

Or install it with `pip install .` and run `blobterm`.

Requires Python ≥ 3.11 on Linux, with bash or zsh. Other shells fall back to bash.

## Build an AppImage

```bash
scripts/build_appimage.sh
# -> dist/BlobTerm-x86_64.AppImage
# -> dist/send-to-blobterm.xpi   (Firefox extension)
```

The script creates or updates `.venv`, bundles the app with PyInstaller, and
packs it with `appimagetool`. It downloads `appimagetool` if it isn't on
`PATH`; set `APPIMAGETOOL=` to use your own copy.

## Tests

```bash
.venv/bin/pip install pytest
.venv/bin/python -m pytest
```

The integration tests start a real bash in a PTY and drive the real window
offscreen (`QT_QPA_PLATFORM=offscreen`).

## Layout

```
src/blobterm/
  app.py            entry point / CLI
  main_window.py    wires everything together
  pty_engine.py     shell process + PTY, reader thread, restart
  shell_init.py     bash/zsh OSC 133 integration scripts
  osc_parser.py     streaming state machine: prompt / echo / output / alt-screen
  blob_manager.py   turns parser events into cards
  blob_model.py     BlockModel data class
  paste_guard.py    stages multi-line blobs into temp scripts
  history.py        persistent gzip command history (yours and the AIs')
  ipc_server.py     localhost bridge (Firefox extension, MCP server)
  ai_session.py     AI sessions: sandboxed shell, own blobs, bridge operations
  mcp_server.py     MCP stdio server for OpenCode, --setup-opencode
  sandbox.py        bubblewrap sandbox + work-dir validation
  ansi.py           ANSI decoding, stripping, HTML export
  shortcuts.py      app-wide key handling, paste-to-file
  theme.py          colors + stylesheet
  widgets/          BlobCard, TerminalFeed, InputBar
  fallback/         RawView (pyte-based full-screen terminal)
firefox-extension/  "Send to BlobTerm" (Manifest V3)
```

See [CHANGELOG.md](CHANGELOG.md) for release history.
