# BlobTerm v2: Rust + libcosmic rewrite

Goal: the same features as the Python version (v1.2.0-dev, commit `91a6a56`)
with at least the same hardness, plus:

- a native COSMIC look built on libcosmic (theme, accent colour, header bar,
  light/dark), which also works on other Wayland and X11 desktops;
- two extra sandbox layers inside bubblewrap: **Landlock** and **seccomp**;
- **Windows** support, with the AI sandbox running in WSL2;
- a single binary.

The Python sources stay in `src/` as the reference until v2 replaces them.

## Workspace

| crate | contents | ported from |
| --- | --- | --- |
| `blobterm-core` | OSC 133 parser (nonce), blob model, ANSI → styled spans, history (gzip JSONL, same file format), paste guard, shell init scripts | osc_parser, blob_model, ansi, history, paste_guard, shell_init |
| `blobterm-sandbox` | work-dir validation, bwrap spec, placeholders, marker scan, identity, firewall rules, pasta, Landlock + seccomp (`sandbox-init`) | sandbox.py |
| `blobterm-pty` | openpty, setsid/ctty, pidfd exit, reader thread with backpressure, resize | pty_engine |
| `blobterm-bridge` | HMAC bridge: `/health`, `/send` (Firefox, unchanged protocol), `/ai/<op>` (scoped MACs) | ipc_server |
| `blobterm-mcp` | MCP stdio server and bridge client, `--setup-opencode` | mcp_server |
| `blobterm` (bin) | libcosmic GUI, AI sessions/controller, CLI | main_window, ai_session, dialogs, widgets, theme |

One binary, `blobterm`:
- default: GUI
- `--mcp`, `--setup-opencode`, `--clear-history`
- hidden `__sandbox-init`: runs inside bwrap, applies Landlock and seccomp, then execs bash.

## Security checklist (each needs a test)

All items are covered by `cargo test` and/or the end-to-end review 7 against the
shipped AppImage (hostile AI over MCP, forged bridge requests).

From the Python version and review passes 2–6:

- [x] Bridge: HMAC with the pairing token; `/health` challenge proof; timestamp ±120 s; replay cache; MAC scoped per endpoint (`blobterm-send:` for Firefox, `blobterm-ai/<op>:`); Host and Origin checks; client header; body cap; socket timeouts; bounded number of waiting AI requests.
- [x] Bridge "run" always confirms, showing hidden characters.
- [x] OSC 133 marks carry a per-session nonce; cwd travels in the D mark; OSC 7 ignored.
- [x] Paste guard: sanitize control/bidi characters; stage multi-line commands; `is_dangerous` (exit, exec, errexit, logout, kill $$); lines over 4095 bytes refused.
- [x] Clean environment for your own shell (no AppImage variables).
- [x] Work dir:
  - strictly inside `$HOME`, no hidden first component, nothing outside home;
  - must not overlap protected dirs: BlobTerm and OpenCode config, BlobTerm state, `XDG_RUNTIME_DIR`, the BlobTerm package, the source repo, `sys.prefix`, `$APPIMAGE` / the current executable;
  - re-validated on every restart; nested dirs between sessions refused.
- [x] bwrap layout:
  - `--unshare-all --unshare-user`, `--disable-userns` (when bwrap supports it), `--die-with-parent`;
  - `/usr` and `/etc` read-only, no `/opt`;
  - tmpfs over home, `/tmp`, `/run` and `/var/tmp`;
  - work dir bound read-write;
  - staging and init dirs read-only.
- [x] Root protected names (`.git`, `.opencode`, `opencode.json(c)`) are always read-only, using placeholders that are reference-counted per work dir and removed once all sessions using them are closed; `close_all` stops every shell before releasing placeholders.
- [x] Read-only if present: husky, pre-commit, lefthook, `AGENTS.md`, `CLAUDE.md`, `.envrc`, `.vscode`, `.idea`, `.claude`, `.mcp.json`, `.cursor`, `.gemini`, `.codex`, `.continue`, `.windsurf`, `.aider.conf.yml`, and `core.hooksPath` dirs.
- [x] Nested markers that exist at start, and unreadable folders, are read-only; all are mounted, and the session fails above the cap; parent dirs are pinned (bound onto themselves).
- [x] Marker scan (depth 32 / 200k entries, opens nothing) after each command, every 15 s and on close, off the GUI thread; warns about markers the AI created; no false warning for placeholders.
- [x] **Review 6, H-1: no path strings between check and mount.** Done differently and more thoroughly than first planned: bwrap binds only the work dir; `blobterm-sandbox-init` builds every guard inside the namespace through fds (`openat2` RESOLVE_BENEATH|NO_SYMLINKS, `open_tree`/`move_mount`/`mount_setattr`), checks each target's dev/inode against the scan, re-verifies each guard is a read-only mount root, then switches to your uid in a new user namespace (locks the mounts) and drops all capabilities. Tests: replaced repo, symlinked parent (the H-1 attack), symlinked root name all fail closed (exit 96). Original idea: Open every bind source (work dir, protected names, nested markers, parent pins) as an `O_PATH` fd: `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)` from the work-dir fd, or a component-by-component `O_NOFOLLOW` walk. Pass the fds with `--bind-fd` / `--ro-bind-fd`. After start, read the sandbox's `/proc/<pid>/mountinfo` (pid from `--info-fd`) and check that each guard sits at the expected path with the expected dev/inode; kill the sandbox if not. Test: a symlink swapped between scan and mount must never expose a host folder.
- [x] Review 6, M-1: gone: guards are no longer bwrap arguments (cap 8192 guards). Original note: count bwrap arguments (its limit is 9000; better to pass them with `--args FD`). Fail closed with a clear message above the cap.
- [x] Review 6, M-2: identity (dev/inode) check covers nested locked files too, not just root entries.
- [x] Review 6, M-3 (scan side; README text still to do): don't scan or pin inside `node_modules`, `.venv`, `venv`, `target` or `__pycache__` (EXDEV/EBUSY breaks `npm ci` and `rm -rf`). Document that moving files across locked folders makes a copy.
- [x] Review 6, L-1/L-2: collect unreadable folders in the initial scan (don't blame the AI); keep separate budgets for identity restarts and shell exits.
- [x] Identity watch (inotify) → kill and re-lock the sandbox; restart budget; known limitation documented (the replace race, accepted by the user).
- [x] Network: off by default. When on: pasta `--config-net --no-map-gw -T none -U none -t none -u none`, plus nftables inside the netns. The firewall rejects private, LAN, link-local, CGNAT and multicast ranges, the host's own addresses and on-link prefixes (one rule per range), and allows DNS to the resolver. Without pasta: explicit confirmation before sharing the host network.
- [x] `prctl(PR_SET_PDEATHSIG)` in the PTY child (replaces setpriv) so the sandbox dies with BlobTerm.
- [x] NEW: Landlock (best available ABI): read/execute on the system paths, read-write on the work dir, `$HOME` (tmpfs), `/tmp`, `/var/tmp`, `/run`, `/dev`; no device nodes; `/` itself not writable. Scopes (ABI 6+): no abstract-unix sockets or signals outside the sandbox (tested against a host abstract socket with host networking). Network rules deliberately not used: the netns and firewall already decide, and local test servers must keep working.
- [x] NEW: seccomp deny-list (classic BPF, default allow; x32/i386 refused):
  - `ptrace`, `process_vm_*`, `keyctl`/`add_key`/`request_key`;
  - `bpf`, `perf_event_open`, `userfaultfd`;
  - `mount`-family calls, `unshare`/`setns`/`clone3` with namespace flags;
  - kexec, module loading;
  - the `io_uring_*` calls;
  - `ioctl` `TIOCSTI` and `TIOCLINUX`;
  - `personality`.
- [x] MCP:
  - robust to bad input (always answers, never crashes);
  - a per-session open lock;
  - "ended by the user" is not reopened silently, and needs approval again;
  - labels sanitized ("you" is reserved);
  - the agent file denies everything first, then allows only `blobterm_*` and `question`.
- [x] AI sessions:
  - at most 8 sessions; at most 3 pending approvals, 8 waiters per key;
  - 64 MB of captured output per session; 2 MB per blob; 30k characters per reply;
  - restart backoff, then a failed state;
  - every AI command recorded in the AI history (truncated, never skipped).
- [x] UI:
  - AI history never goes into your input box;
  - AI cards have no Run or Edit button;
  - no auto-switch while you're in a full-screen program, running a command or typing; a badge shows instead;
  - Ctrl+C in the AI view interrupts the AI;
  - plain text everywhere (no HTML).
- [x] `setup_opencode` keeps the file mode, never overwrites the first backup, and handles `mcp` not being a dict.

## Features to keep

- Blob feed: input and output cards (cwd, time, exit badge, duration), ANSI colours, `\r` progress lines, copy/save/collapse, re-run and edit for your own cards.
- Raw full-screen view for vim/htop/less, with an alacritty_terminal grid.
- Input box: multi-line, Shift+Enter, history (Up/Down, persistent), 📋 Paste, stdin while a command runs, Ctrl+C/D/Z/L/B.
- Firefox bridge plus pairing dialog; the Firefox extension stays protocol-compatible.
- NEW (user request): a Chrome/Chromium extension (`chrome-extension/`, MV3 service worker) with the same features and the same signed protocol.
- AI: mode bar with auto-switch, AI header (network toggle, interrupt, end), AI history dialog, work-dir approval dialog ("always allow").
- Colours: defaults are Midnight violet/amber. In v2 the COSMIC theme is the base: blob accents stay user-configurable, and the window follows the system theme.
- Output memory cap: 8 MB per block, with the first 1 MB kept.

## Notes from phase 6 (GUI testing)

- X11 works natively and so does Wayland. A crash in
  `xkb_x11_keymap_new_from_device` came from a mismatched libxkbcommon /
  libxkbcommon-x11 pair on the test machine (a 1.14 beta in `/usr/local`).
  `check_xkb_pair()` warns about this on stderr, and the AppImage bundles a
  matched pair.
- `ESC[K` after `\r` erases to the end of the line. v1 blanked the whole line, so
  `\rtext ESC[K` progress lines vanished.
- `Pty::spawn_channel`: the sink uses `try_send` and gives up once `stop()`
  starts. Before, a full channel could deadlock stop/join (regression test).
- A late prompt mark is no longer misread as Ctrl+C. Commands sent between a D
  mark and the next prompt wait in a queue.
- All producers go through a bounded inbox with one coalesced wake-up, so
  `drain()` takes at most 12 ms per call. Timers run only while something is
  pending, so an idle window doesn't wake up.
- 💾 Save asks in-app first (no-follow write); 📂 Browse… opens the portal. A
  missing or broken file-chooser portal used to hang Save silently.
- strace/gdb don't work for the AI (ptrace is denied by seccomp). Moving files
  across locked folders makes a copy (EXDEV), and removing a locked mount point
  fails with EBUSY.

## Windows (phase W)

- GUI: the same libcosmic app, built for Windows (`portable-pty`/ConPTY for your own shell: PowerShell, or WSL bash).
- AI sandbox: `wsl.exe -d <distro> -- blobterm __sandbox-host …`, which runs the Linux sandbox code inside WSL2 (bwrap, pasta, nft available there).
- The bridge and MCP are unchanged; the work dir is translated with `wslpath`.

## Phases

1. Workspace, plus a libcosmic hello-window spike.
2. `blobterm-core`, with the Python unit tests ported.
3. `blobterm-pty` and the shell integration test (bash and zsh).
4. `blobterm-sandbox`, including Landlock and seccomp, with the attack tests from reviews 3–6 ported.
5. `blobterm-bridge` and `blobterm-mcp`, plus end-to-end AI tests.
6. GUI: feed, cards, input, raw view, mode bar, dialogs, colours.
7. Packaging: AppImage, `.deb`, release build.
8. Windows/WSL2.
9. Review passes until clean, then publish v2.0.0. Before pushing: remove the v1 Python code from `main` so only v2 remains (user request; confirm the exact method with the user first).
