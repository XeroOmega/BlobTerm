# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- **AI agents (OpenCode)** can use BlobTerm through a built-in MCP server
  (`blobterm --mcp`). Set it up with `blobterm --setup-opencode`, which also
  adds a `blobterm` agent whose own shell and edit tools are disabled.
  - Each AI session has its own shell, sandboxed with bubblewrap: only the
    approved work directory is visible and writable, system folders are
    read-only, and there is no network unless you enable it for that session.
  - **Two modes, You and AI**, switched automatically: BlobTerm shows an AI's
    feed when it runs a command and returns to yours as soon as you type.
  - **Separate AI history** (`ai-history.jsonl.gz`) records which AI (agent and
    model) ran each command, and in which work directory. **📜 AI history**
    lists it.
  - An AI can read back only its own blobs, never yours.
  - With **passt** installed, "network on" means internet only: no access to
    localhost services, the X display or D-Bus.
  - Network on means internet only: a firewall inside the sandbox blocks the
    LAN and this computer's own addresses.
  - Git is read-only for the AI. The `.git` folder and OpenCode's project config
    (`.opencode/`, `opencode.json(c)`) at the work-dir root are read-only mounts,
    and empty placeholders are used while they don't exist. Existing nested
    repos, configs, hook setups and `AGENTS.md` are read-only too. A
    protected file replaced on your side re-locks the sandbox right away.
    BlobTerm warns about repos and config the AI creates.
  - The sandbox dies with BlobTerm, even after a crash, and the AI's ports
    aren't published on your computer.
  - Known limitation: a locked file in the project root that you replace
    during a session has a millisecond window before it is locked again.
    BlobTerm warns you to re-check it.
  - Work directories must be project folders inside your home, and they are
    checked again on every shell restart.
  - The `blobterm` OpenCode agent starts from "deny everything".
- **New color scheme, "Midnight violet/amber"**: your commands are amber,
  output is cyan, and AI commands are violet, on a dark indigo background.
- **🎨 Colors** dialog: change any blob or window color and the 16-color
  palette used for program output. Changes apply live and are saved in
  `~/.config/blobterm/colors.json`, which you can also edit by hand. The
  defaults are the scheme above.
- **📋 Paste** button next to Run in the command input box. It is disabled
  while the clipboard has no text.
- **Persistent command history** across sessions, kept in a gzip file capped
  at 5,000 commands. Commands starting with a space aren't saved, and
  `--clear-history` erases the file.

- 🦊 **Pair Firefox** button and the extension's settings page (pairing code,
  connection test, permission grant).
- Shell-exit detection through a pidfd, so the exit is noticed even when a
  background job keeps the terminal open.
- A warning banner when shell integration isn't detected, instead of waiting
  forever.

### Security
- **Bridge authentication:** requests must be signed with a pairing secret
  (HMAC-SHA256, timestamp and replay protection), and BlobTerm proves its
  identity before the extension sends anything. Before, any local process, any
  other user on the machine, or any other browser extension could run commands.
- **Run from Firefox always asks:** BlobTerm shows the exact text, including
  characters that were hidden on the page.
- **Shell marks can't be forged:** OSC 133 marks carry a per-session nonce, so
  program output can no longer fake "command finished", exit codes or the
  working directory. The cwd is now URL-encoded correctly in zsh too.
- **Plain-text labels:** all labels and dialogs showing the cwd, file names
  or errors are plain text, so a folder name can no longer inject HTML.
- **Control and bidi characters** are removed from pasted and loaded text, and
  commands containing them are never typed into readline.
- **PasteGuard** also catches `exec`, `logout`, `set -o errexit` and `kill $$`,
  and no longer reacts to `exit` inside comments or strings.
- **Ctrl+B paste-to-file** refuses to follow symlinks.
- **`/health`** requires the client header, so web pages can't detect BlobTerm.
- **Bridge connections** time out after 15 s.
- **`clear` from output:** only the `clear`/`reset` commands wipe the feed; other
  programs' clear-screen output no longer does.
- **Build download:** `appimagetool` is pinned to 1.9.1 and its SHA-256 is
  verified before it runs.
- **AppImage environment:** the AppImage's bundled-library paths
  (`LD_LIBRARY_PATH` and similar) no longer leak into your shell.

### Fixed
- **Memory:** huge output (`yes`, `cat` of a big log) no longer grows memory
  without limit. Each block keeps its first 1 MB and its last 7 MB, and the
  reader applies backpressure.
- **Blank output:** long runs of blank output no longer slow down quadratically.
- **Crashed full-screen programs:** a program that crashes without leaving full
  screen no longer leaves BlobTerm stuck in the raw view; the next prompt
  restores the feed.
- **Unterminated escape sequences** hold back at most 4 KB of output (it was 64 KB).
- **Long input lines:** lines over 4095 bytes sent to a running program are
  refused with an explanation. The terminal would silently cut them off.
- **System bash config:** `/etc/bash.bashrc` was loaded twice on Debian and Ubuntu.
- **Your own `HISTCONTROL`** setting is kept, and zsh no longer records
  BlobTerm's helper commands in history.
- One-line output cards were clipped and showed a scrollbar, because a trailing
  newline was rendered as an extra empty row.

## [1.1.1] - 2026-12-22

### Fixed
- Arrow keys now work in full-screen programs (vim, less, htop, btop, nano).
  The raw view referenced a `pyte.modes.DECCKM` constant that doesn't exist,
  so every arrow keypress raised an error and was dropped.
- Home/End follow application cursor-key mode, and Ctrl/Shift/Alt+arrows send
  xterm-style modified sequences (e.g. `ESC [1;5D` for Ctrl+Left).

## [1.1.0] - 2026-12-22

### Added
- **Firefox extension "Send to BlobTerm"** (Manifest V3, `firefox-extension/`):
  - **📥 Load in BlobTerm** and **▶ Run in BlobTerm** buttons above every `<pre>`
    code block, kept up to date on streaming AI chat pages by a `MutationObserver`.
    Each button shows "✓ Sent!" or "✗ BlobTerm closed".
  - Right-click menu items for selected text: *Load into BlobTerm Input*,
    *Run Immediately in BlobTerm*, *Save Blob to File in BlobTerm*.
- **Localhost IPC bridge** (`blobterm.ipc_server.BlobTermBridge`) on
  `127.0.0.1:47321` with `GET /health` and `POST /send`
  (`{"code", "action": "load" | "run" | "save_file"}`):
  - `load` puts the blob in the input box and brings the window forward.
  - `run` executes it through PasteGuard.
  - `save_file` writes `blob_YYYYMMDD_HHMMSS.txt` to the current directory and
    inserts the file name into the input box.
- `.xpi` packaging: `scripts/build_appimage.sh` now also produces
  `dist/send-to-blobterm.xpi`.
- New application icon.

### Changed
- The AppImage is now written to `dist/BlobTerm-x86_64.AppImage` (no version
  in the file name).

### Security
- The bridge rejects web-page origins, requests without the
  `X-BlobTerm-Client` header, and foreign `Host` headers (DNS rebinding).
- Injected buttons ignore clicks generated by page scripts.

## [1.0.0] - 2026-12-22

### Added
- Blob terminal: commands become **red input blobs** and their output becomes
  **teal output blobs**, with working directory, timestamp, exit-code badge,
  duration, ANSI colors and Copy / Run / Edit / Save / Collapse actions.
- bash and zsh integration with a streaming **OSC 133** parser (prompt, echo,
  output and exit code) and OSC 7 cwd tracking.
- **PasteGuard**: multi-line or large blobs run from a private temp script.
  `source` keeps `cd` and `export` effects, and blobs containing `exit` or
  `set -e` run in a child shell so the session survives.
- **Ctrl+B Paste-to-File**: saves the clipboard to a file in the current
  directory and inserts its name into the input box.
- **TUI fallback**: alternate-screen programs (vim, less, htop) switch to a
  pyte-backed raw terminal view.
- Multi-line input box with history; while a command runs, input goes to its
  stdin. Ctrl+C interrupts the command or copies the selection.
- Shell crash detection with a one-click restart.
- AppImage builder (`scripts/build_appimage.sh`) using PyInstaller and appimagetool.

[Unreleased]: https://github.com/XeroOmega/BlobTerm/compare/v1.1.1...HEAD
[1.1.1]: https://github.com/XeroOmega/BlobTerm/compare/v1.1.0...v1.1.1
[1.1.0]: https://github.com/XeroOmega/BlobTerm/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/XeroOmega/BlobTerm/releases/tag/v1.0.0
