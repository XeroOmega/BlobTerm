# BlobTerm

A Linux terminal built for the copy‑paste workflow with AI assistants.
Every command you run becomes an **amber input blob**, and everything it prints
becomes a **cyan output blob** with its exit code, working directory and
timing. Multi-line scripts pasted from a chat run as one unit, and every blob
can be copied, re-run, edited or saved with one click. Local AI agents
(OpenCode) can run their own **violet blobs** in a sandbox, and you watch
them live.

<img src="assets/blobterm.png" width="128" alt="BlobTerm icon">

![BlobTerm main window](docs/screenshot.png)

Version 2 is a rewrite in Rust with [libcosmic](https://github.com/pop-os/libcosmic):
a single 13 MB binary with the native COSMIC look (it follows your system's
light/dark theme and accent colour). It runs natively on **Wayland and X11**,
on any desktop, and on **Windows through WSL2**. The AI sandbox gained two
more layers: **Landlock** and **seccomp**.

## Features

- **Blob feed**: input and output cards with cwd, timestamp, ✓/✗ exit badge
  and duration. Output keeps its ANSI colours (16/256/truecolor, bold,
  underline) and handles `\r` progress bars. Huge outputs stay fast: a card
  shows the newest 2,000 lines, and 📋 Copy / 💾 Save always have all of it.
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
  real terminal view built on [alacritty_terminal](https://github.com/alacritty/alacritty).
  Every key goes to the program; Ctrl+Shift+V pastes.
- **✂ Select** on any card lets you select and copy part of it.
- **Persistent history**: Up/Down recall commands from earlier sessions too.
  History is kept in a small gzip file, `~/.local/state/blobterm/history.jsonl.gz`
  (override with `$BLOBTERM_HISTFILE`), capped at the last 5,000 commands
  (about 100 KB). The file is private (`0600`), commands over 100 KB are
  skipped, and, as in bash, **commands starting with a space aren't saved**.
  `blobterm --clear-history` erases it.
- **Your own colours**: **🎨 Colors** lets you set every blob colour (yours, AI,
  output, backgrounds, badges, buttons) and the 16 ANSI colours programs use.
  Changes apply immediately. Only the colours you change are saved, in
  `~/.config/blobterm/colors.json` (override with `$BLOBTERM_COLORS`). You can
  also edit that file by hand, for example
  `{"output": "#00ff88", "ansi": [null, "#ff5555"]}`. Delete it, or press
  *Reset to defaults*, to go back to the built-in Midnight violet/amber scheme.
- **Crash recovery**: if the shell exits, a banner offers a one-click restart.
  Running a command also restarts it.
- **Light on resources**: an idle window doesn't wake up at all (no timers
  while nothing is pending).

## Install

### AppImage (any distro)

Download `BlobTerm-x86_64.AppImage` from the
[releases](https://github.com/XeroOmega/BlobTerm/releases), then:

```bash
chmod +x BlobTerm-x86_64.AppImage
./BlobTerm-x86_64.AppImage
```

For AI agents, install the sandbox tools from your distro (the window works
without them):

| distro | command |
| --- | --- |
| Debian, Ubuntu, Pop!_OS, Mint | `sudo apt install bubblewrap passt nftables` |
| Fedora | `sudo dnf install bubblewrap passt nftables` |
| Arch, Manjaro | `sudo pacman -S bubblewrap passt nftables` |
| openSUSE | `sudo zypper install bubblewrap passt nftables` |

`bubblewrap` is required for AI sessions. `passt` makes "network on" mean
*internet only* (without it, BlobTerm asks before sharing your computer's
network). `nftables` provides the firewall inside the AI's network.

### Debian / Ubuntu package

```bash
sudo apt install ./blobterm_2.0.0_amd64.deb
```

The package uses your system's libraries and pulls in `bubblewrap`; `passt` and
`nftables` are recommended.

### Requirements

- Linux with glibc 2.35 or newer (Ubuntu 22.04+, Debian 12+, Fedora 36+, any
  current Arch), x86_64.
- Wayland or X11. A GPU isn't needed: without one BlobTerm draws in software.
- bash or zsh for your own shell (others fall back to bash).
- For AI sessions: bubblewrap and unprivileged user namespaces (the
  default on almost all distros; see [Ubuntu 24.04 and AppArmor](#ubuntu-2404-and-apparmor)).

## AI agents (OpenCode)

BlobTerm includes an [MCP](https://modelcontextprotocol.io/) server, so an
OpenCode agent can run commands in BlobTerm and read back their output.

```bash
./BlobTerm-x86_64.AppImage --setup-opencode     # or: blobterm --setup-opencode
```

This adds a `blobterm` server to `~/.config/opencode/opencode.json` (the old
file is backed up as `opencode.json.blobterm-backup`). It also adds a
**`blobterm` agent** that starts from "deny everything". It may only use
BlobTerm and ask you questions: no own shell, no edits, no file reading on
the host (it uses `cat` inside the sandbox), no subagents, no other MCP
servers, no web. Everything it does goes through BlobTerm. Restart OpenCode,
keep BlobTerm running, and pick the agent with Tab. (Other agents can call the
BlobTerm tools too, but they keep their own unsandboxed shell.)

**Rules the AI can't break.** The kernel enforces them with
[bubblewrap](https://github.com/containers/bubblewrap), Landlock and seccomp;
they are not instructions the AI is asked to follow:

- The **work directory** is the folder OpenCode runs in. It is the only folder
  of yours the AI can see or write. `~/.ssh`, `~/.config`, browser profiles and
  your other projects don't exist inside the sandbox, and `/usr` and `/etc` are
  read-only. A work directory must be a project folder inside your home. Your
  home itself, hidden folders (`~/.config`, `~/.ssh` …), anything outside home
  (`/tmp`, `/mnt` …) and folders nested inside another AI's work directory are
  refused, and so are folders your shell runs programs from (`~/bin`, `~/go/bin`
  and any folder in home on your `PATH`). The folder is checked again every
  time the sandboxed shell restarts.
- **No network** until you tick **🌐 Network** for that session. Ticking it
  restarts the AI's shell. With **passt** installed, "network on" means
  *internet only*: the AI gets its own network through `pasta`, and a firewall
  inside it (nftables, which the AI can't change) blocks your LAN (router, NAS,
  printers), this computer's own addresses, localhost, the X display and
  D-Bus. DNS still works. Without passt, BlobTerm warns you first and then has
  to share your computer's network; then only Landlock (Linux 6.12+) keeps the
  AI away from abstract Unix sockets on your computer.
- **Git is read-only for the AI**: `git status`, `diff` and `log` work, but
  commits are yours. The whole `.git` folder is locked, so the AI can't plant
  hooks or `core.fsmonitor`, which would run *outside* the sandbox the next
  time you (or your prompt) run git there.
- **OpenCode's project config is locked too:** `.opencode/`, `opencode.json`,
  `opencode.jsonc`, `.claude/` and `.mcp.json` are read-only for the AI.
  OpenCode and other agents load them outside the sandbox, so they could
  otherwise add MCP servers, hooks or loosen permissions.
  Where these (or `.git`) don't exist, BlobTerm puts empty placeholders there
  during the session (an empty folder, or `{}`) and removes them afterwards.
- Also read-only, if they already exist anywhere in the work dir:
  - nested git repos and OpenCode configs;
  - hook setups (`.husky`, `.pre-commit-config.yaml`, `lefthook.yml`), and
    whatever host-side git would read or run from the work dir: `core.hooksPath`
    folders set in any git config (an empty placeholder if the folder doesn't
    exist yet), config files pulled in with `include.path`, and git folders a
    `.git` file points to;
  - `AGENTS.md` / `CLAUDE.md`, which your other, unsandboxed agents read;
  - other agents' configs (`.claude`, `.mcp.json`, `.cursor`, `.gemini`,
    `.codex`, `.continue`, `.windsurf`, `.aider.conf.yml`);
  - `.envrc`, `.vscode` and `.idea`.

  Dependency and build folders (`node_modules`, `.venv`, `venv`, `target`,
  `__pycache__`) aren't searched, so `npm ci` and `rm -rf target` keep working.
  Anything locked once stays locked for the rest of the session, even if a
  later check skips it.
- A file to be locked that has a second hard link somewhere is refused (the
  other name would stay writable): BlobTerm says which one, and you replace it
  with a copy.
- **How the locks are built:** each lock is a read-only mount, created inside
  the sandbox from file descriptors (`openat2` with no symlinks allowed,
  `open_tree`, `mount_setattr`), checked against what BlobTerm scanned, and
  then sealed: the AI's shell runs as you, in a new user namespace, without
  any capabilities, so it can't remove or replace a mount. A folder swapped for
  a symlink between the scan and the mount makes the sandbox refuse to start.
- **Landlock** (Linux 5.13+) limits writes to the work dir and the sandbox's
  own temp folders and forbids device nodes. On Linux 6.12+ it also blocks
  connections to abstract Unix sockets and signals to processes outside the
  sandbox. Where the kernel has no Landlock, bubblewrap and seccomp still apply.
- **seccomp** blocks `ptrace` (so `strace` and `gdb` don't work for the AI),
  reading other processes' memory, the kernel keyring, `bpf`,
  `perf_event_open`, `userfaultfd`, `io_uring`, new namespaces and mounts,
  kernel modules, kexec, injecting keystrokes into a terminal (`TIOCSTI`), and
  `AF_VSOCK` sockets (under WSL2 they would reach Windows directly).
- The AI's shell gets no open files from BlobTerm besides its terminal.
- Moving a file across a locked folder makes a copy, and deleting a locked
  folder fails with "device or resource busy". That's the lock working.
- If one of the locked files is replaced on your side (an editor's save,
  `git checkout`, `git clean`), BlobTerm restarts the AI's sandbox right away
  so it's locked again, and tells you. If the AI *creates* such a file or
  repo, BlobTerm shows a warning (checked after each command, every 15 s, and
  when the session ends). Look at it before using git or OpenCode there.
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
you type, you're back in your own terminal. While you're typing, running a
command or using a full-screen program, BlobTerm doesn't switch; the AI's
button gets a ● instead. The input box always runs commands in *your* shell
and always has *your* history. AI cards have no ▶ Run or ✎ Edit button, so
AI-written text is never one click away from running unsandboxed. In an AI's
view, Ctrl+C interrupts the AI's command.

**Separate histories.** Your commands go to `history.jsonl.gz`. AI commands go
to `ai-history.jsonl.gz` in the same folder (override with
`$BLOBTERM_AI_HISTFILE`), each with **who ran it** (agent · model), the
client, and the work directory. **📜 AI history** lists them (every AI command,
including ones that start with a space). An AI can read back only its own
blobs, never yours.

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

## Windows (WSL2)

BlobTerm runs inside WSL2 and shows up as a normal Windows window through
WSLg, which is built into Windows 11 and Windows 10 (21H2 and later). The AI
sandbox is the same Linux sandbox as above.

1. Install WSL with Ubuntu, in PowerShell: `wsl --install -d Ubuntu`, then
   restart. (Already have WSL? `wsl --update` makes sure WSLg is current.)
2. In the Ubuntu terminal, download the `.deb` from the releases and install it:

   ```bash
   sudo apt update
   sudo apt install ./blobterm_2.0.0_amd64.deb passt nftables
   ```

   The AppImage works too; WSL often lacks FUSE, so run it with
   `./BlobTerm-x86_64.AppImage --appimage-extract-and-run`.
3. Start it with `blobterm &` in the Ubuntu terminal, or from the Start menu
   (WSLg adds it under *Ubuntu*).

**OpenCode inside WSL** (simplest): install OpenCode in Ubuntu and run
`blobterm --setup-opencode` there, exactly as on Linux.

**OpenCode on Windows:** run this once in the Ubuntu terminal:

```bash
blobterm --setup-opencode-windows
```

It writes the `blobterm` server and agent into your Windows OpenCode config
(`%USERPROFILE%\.config\opencode`) with the command
`wsl.exe -d Ubuntu --exec blobterm --mcp`. Keep your projects inside the Ubuntu
home (in Explorer: `\\wsl.localhost\Ubuntu\home\<you>`): an AI work directory
must be inside your Linux home, so folders on `C:` are refused.

**Browser extensions on Windows** work too: WSL forwards `127.0.0.1:47321`
from Windows to BlobTerm, so Firefox or Chrome on Windows pair and send blobs
as described below.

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
| Ctrl+Shift+V | paste into a full-screen program |
| Shift+click ▶ Run | load a previous command into the input instead of running it |

## Browser extensions: Send to BlobTerm

The extensions add **📥 Load in BlobTerm** and **▶ Run in BlobTerm** buttons
above every code block (ChatGPT, Claude, Gemini, GitHub, docs…). They also add
three right-click items for selected text: *Load into BlobTerm Input*,
*Run in BlobTerm (asks first)* and *Save Blob to File in BlobTerm*.

They talk to BlobTerm over a local-only bridge at `http://127.0.0.1:47321`,
which starts automatically with BlobTerm. If BlobTerm isn't running, the
button shows **✗ BlobTerm closed**.

### Chrome, Chromium, Edge, Brave

1. Unzip `send-to-blobterm-chrome.zip` from the releases (or use the
   `chrome-extension/` folder of this repository).
2. Open `chrome://extensions`, turn on **Developer mode** (top right).
3. Click **Load unpacked** and pick the unzipped folder.

### Firefox

**Temporary (any Firefox):**

1. Open `about:debugging#/runtime/this-firefox`.
2. Click **Load Temporary Add-on…** and pick `firefox-extension/manifest.json`
   (or `send-to-blobterm.xpi`).
3. It stays loaded until Firefox restarts.

**Permanently:** release Firefox only installs add-ons signed by Mozilla.
Either sign `send-to-blobterm.xpi` through
[addons.mozilla.org](https://addons.mozilla.org/developers/) (an unlisted add-on
is enough), or use Firefox Developer Edition / Nightly with
`xpinstall.signatures.required = false` in `about:config`, then open the
`.xpi` file with Firefox.

### Pair it (once)

The extension's settings page opens after install. You can also reach it from
its toolbar button or the browser's extension settings.

1. In BlobTerm, click **🔗 Pair browser** and copy the pairing code.
2. Paste it into the extension's settings page and click **Save & test**.
3. Click **Grant permissions** if the browser hasn't granted access to pages
   yet.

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

## Troubleshooting

### Ubuntu 24.04 and AppArmor

Ubuntu 24.04 and later restrict unprivileged user namespaces, which bubblewrap
needs. If an AI session stops with *"AppArmor restricts user namespaces on
this system"*, allow them for bubblewrap with this profile (the same thing
Flatpak-style sandboxes need):

```bash
sudo tee /etc/apparmor.d/bwrap-blobterm >/dev/null <<'EOF'
abi <abi/4.0>,
include <tunables/global>

profile bwrap-blobterm /usr/bin/bwrap flags=(unconfined) {
  userns,
  include if exists <local/bwrap-blobterm>
}
EOF
sudo apparmor_parser -r /etc/apparmor.d/bwrap-blobterm
```

This lets every program that uses `/usr/bin/bwrap` create user namespaces.

### X11: crash at start in `xkb_x11_keymap_new_from_device`

This happens to every X11 app on the system (COSMIC apps too) when
`libxkbcommon` and `libxkbcommon-x11` come from different versions, usually a
newer `libxkbcommon` in `/usr/local/lib` without its `-x11` half. BlobTerm
prints a warning naming both folders. The AppImage brings a matched pair and
isn't affected. For the `.deb` or a source build, remove the extra library or
install its matching `-x11` part.

### Save doesn't open a file chooser

💾 Save asks for the file name in BlobTerm itself; **📂 Browse…** opens your
desktop's file chooser (through the XDG desktop portal), if there is one.

## Build from source

Needs Rust 1.93+ and the libxkbcommon headers
(`sudo apt install libxkbcommon-dev pkg-config`).

```bash
cargo build --release -p blobterm -p blobterm-sandbox
target/release/blobterm [--shell /bin/zsh] [--cwd ~/project]
```

`blobterm-sandbox-init`, the sandbox helper, must stay next to `blobterm`.

Packages:

```bash
scripts/build_appimage.sh   # -> dist/BlobTerm-x86_64.AppImage, the .xpi and the Chrome .zip
scripts/build_deb.sh        # -> dist/blobterm_<version>_amd64.deb
```

`build_appimage.sh` downloads a pinned, checksummed `appimagetool` and AppImage
runtime if they aren't on `PATH` (set `APPIMAGETOOL=` / `RUNTIME_FILE=` to use
your own). The release workflow builds both on Ubuntu 22.04, so they run on
older distros too.

## Tests

```bash
cargo test
```

The tests start real shells in a PTY and real sandboxes, including the attacks
from earlier security reviews (a folder swapped for a symlink between scan and
mount, nested repos, a flooding command, network on = internet only). Tests
that need bubblewrap are skipped where it isn't installed.

## Layout

```
crates/
  blobterm/          the window (libcosmic): feed, cards, input, full-screen view,
                     dialogs, colours, CLI
  blobterm-ai/       AI sessions: sandboxed shells, own blobs, approvals, AI history
  blobterm-sandbox/  work-dir rules, bwrap spec, marker scan, firewall, pasta;
                     blobterm-sandbox-init: fd-based locks, Landlock, seccomp
  blobterm-bridge/   local HMAC bridge (browser extensions, MCP server)
  blobterm-mcp/      MCP stdio server for OpenCode, --setup-opencode
  blobterm-pty/      PTY, shell process, reader thread
  blobterm-core/     OSC 133 parser, blob model, ANSI, history, paste guard
chrome-extension/    "Send to BlobTerm" for Chrome/Chromium (Manifest V3)
firefox-extension/   "Send to BlobTerm" for Firefox (Manifest V3)
scripts/             AppImage and .deb builds
```

See [CHANGELOG.md](CHANGELOG.md) for release history.
