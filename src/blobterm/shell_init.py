"""Shell integration for BlobTerm (OSC 133 semantic prompts).

BlobTerm launches the user's shell with a small wrapper rc file that first
sources the user's normal configuration and then installs hooks emitting:

* ``ESC ] 133 ; A ; bt=<nonce> BEL``  – prompt starts
* ``ESC ] 133 ; B ; bt=<nonce> BEL``  – prompt ends (shell is waiting for input)
* ``ESC ] 133 ; C ; bt=<nonce> BEL``  – command output starts
* ``ESC ] 133 ; D ; <rc> ; bt=<nonce> ; cwd=<url-encoded path> BEL``
  – command finished with exit code ``rc`` in directory ``cwd``

``<nonce>`` is a random per-session secret that exists only in non-exported
shell variables, so programs run in the terminal cannot forge these marks
(e.g. a malicious file printed with ``cat`` faking "command finished" or a
different working directory).  Unauthenticated marks are ignored.

The parser in :mod:`blobterm.osc_parser` turns these into Qt signals.
Only bash and zsh are supported; any other shell falls back to bash.
"""

from __future__ import annotations

import os
import secrets
import shutil
import sys
import tempfile
from dataclasses import dataclass, field

BASH_INIT = r"""
# ---- BlobTerm bash integration (generated) ----
# (Debian/Ubuntu/Arch bash already read /etc/bash.bashrc before --rcfile.)
if [ -f "$HOME/.bashrc" ]; then . "$HOME/.bashrc"; fi

# BlobTerm draws its own input box: keep the in-terminal prompt minimal.
bind 'set enable-bracketed-paste off' 2>/dev/null
HISTCONTROL="ignorespace${HISTCONTROL:+:$HISTCONTROL}"

__blobterm_urlencode() {
    local LC_ALL=C s="$1" out="" c i
    for (( i = 0; i < ${#s}; i++ )); do
        c="${s:i:1}"
        case "$c" in
            [a-zA-Z0-9/._~-]) out+="$c" ;;
            *) printf -v c '%%%02X' "'$c"; out+="$c" ;;
        esac
    done
    printf '%s' "$out"
}

__blobterm_precmd() {
    printf '\e]133;D;%s;bt=@NONCE@;cwd=%s\a' "${__blobterm_rc:-0}" "$(__blobterm_urlencode "$PWD")"
    PS1='\[\e]133;A;bt=@NONCE@\a\]$ \[\e]133;B;bt=@NONCE@\a\]'
    PS2=''
}

# PS0 is expanded after a command line is read, right before execution.
PS0='\e]133;C;bt=@NONCE@\a'

if [[ -n "${bash_preexec_imported:-}${__bp_imported:-}" ]]; then
    # bash-preexec (starship, atuin, ...) owns PROMPT_COMMAND and restores $?
    # before each precmd function; run last so our prompt wins.
    __blobterm_bp_precmd() { __blobterm_rc=$?; __blobterm_precmd; }
    precmd_functions+=(__blobterm_bp_precmd)
elif [[ "$(declare -p PROMPT_COMMAND 2>/dev/null)" == "declare -a"* ]]; then
    PROMPT_COMMAND=('__blobterm_rc=$?' "${PROMPT_COMMAND[@]}" '__blobterm_precmd')
else
    # Capture $? before any user PROMPT_COMMAND can clobber it.
    PROMPT_COMMAND='__blobterm_rc=$?; '"${PROMPT_COMMAND:+$PROMPT_COMMAND; }"'__blobterm_precmd'
fi
# The session secret lives only in these (non-exported) variables.
export -n PS0 PS1 PS2 PROMPT_COMMAND 2>/dev/null
export BLOBTERM=1
"""

ZSHENV = r"""
# ---- BlobTerm zsh env shim (generated) ----
ZDOTDIR="${BLOBTERM_ORIG_ZDOTDIR:-$HOME}"
[ -f "$ZDOTDIR/.zshenv" ] && . "$ZDOTDIR/.zshenv"
ZDOTDIR="$BLOBTERM_INIT_DIR"
"""

ZSHRC = r"""
# ---- BlobTerm zsh integration (generated) ----
ZDOTDIR="${BLOBTERM_ORIG_ZDOTDIR:-$HOME}"
unset BLOBTERM_INIT_DIR BLOBTERM_ORIG_ZDOTDIR
[ -f "$ZDOTDIR/.zprofile" ] && [[ -o login ]] && . "$ZDOTDIR/.zprofile"
[ -f "$ZDOTDIR/.zshrc" ] && . "$ZDOTDIR/.zshrc"

unset zle_bracketed_paste
setopt HIST_IGNORE_SPACE
autoload -Uz add-zsh-hook

__blobterm_urlencode() {
    emulate -L zsh
    local LC_ALL=C s="$1" out="" c i
    for (( i = 1; i <= ${#s}; i++ )); do
        c="${s[i]}"
        case "$c" in
            [a-zA-Z0-9/._~-]) out+="$c" ;;
            *) out+="$(printf '%%%02X' "'$c")" ;;
        esac
    done
    print -rn -- "$out"
}

# First precmd hook: remember the command's exit status.
__blobterm_precmd() { typeset -g __blobterm_rc=$? }

# Last precmd hook: report status + cwd and install our prompt, re-asserting
# its place at the end so themes (p10k, starship, ...) can't override it.
__blobterm_prompt() {
    printf '\e]133;D;%s;bt=@NONCE@;cwd=%s\a' "${__blobterm_rc:-0}" "$(__blobterm_urlencode "$PWD")"
    PS1=$'%{\e]133;A;bt=@NONCE@\a%}%# %{\e]133;B;bt=@NONCE@\a%}'
    PS2=''
    RPROMPT=''
    RPS1=''
    precmd_functions=(${precmd_functions:#__blobterm_prompt} __blobterm_prompt)
}

__blobterm_preexec() {
    printf '\e]133;C;bt=@NONCE@\a'
}

precmd_functions=(__blobterm_precmd ${precmd_functions:#__blobterm_(precmd|prompt)} __blobterm_prompt)
add-zsh-hook preexec __blobterm_preexec
typeset +x PS1 PROMPT PS2 2>/dev/null
export BLOBTERM=1
"""

# Variables set by PyInstaller / the AppImage runtime that must not leak
# into the user's shell (they point system tools at our bundled libraries).
_FROZEN_ENV_DROP = ("APPDIR", "APPIMAGE", "ARGV0", "OWD", "BLOBTERM_CWD", "QT_PLUGIN_PATH",
                    "QML2_IMPORT_PATH", "QT_QPA_PLATFORM_PLUGIN_PATH")


def clean_frozen_env(env: dict[str, str]) -> None:
    """Undo environment changes made by the PyInstaller bootloader / AppImage."""
    for var in ("LD_LIBRARY_PATH", "LD_PRELOAD"):
        orig = env.pop(var + "_ORIG", None)
        if orig is not None:
            env[var] = orig
        elif getattr(sys, "frozen", False):
            env.pop(var, None)
    if getattr(sys, "frozen", False):
        for var in _FROZEN_ENV_DROP:
            env.pop(var, None)
        for var in [k for k in env if k.startswith("_PYI_") or k.startswith("_MEI")]:
            env.pop(var, None)


@dataclass
class ShellLaunch:
    """Everything needed to spawn an integrated shell."""

    argv: list[str]
    env: dict[str, str]
    init_dir: str
    shell_name: str
    nonce: str = ""
    files: list[str] = field(default_factory=list)

    def cleanup(self) -> None:
        shutil.rmtree(self.init_dir, ignore_errors=True)


def resolve_shell(shell: str | None) -> tuple[str, str]:
    """Return ``(path, kind)`` where kind is ``"bash"`` or ``"zsh"``."""
    shell = shell or os.environ.get("SHELL") or "/bin/bash"
    name = os.path.basename(shell)
    if name in ("bash", "zsh") and shutil.which(shell):
        return shutil.which(shell) or shell, name
    return shutil.which("bash") or "/bin/bash", "bash"


def write_shell_init(shell: str | None = None, base_env: dict[str, str] | None = None,
                     sandbox=None) -> ShellLaunch:
    """Create a private init directory and return how to launch the shell.

    With *sandbox* (a :class:`blobterm.sandbox.SandboxSpec`) the shell is
    always bash, gets a minimal environment and runs inside bubblewrap.
    """
    path, kind = resolve_shell("bash" if sandbox is not None else shell)
    env = dict(base_env if base_env is not None else os.environ)
    if sandbox is not None:
        env = sandbox.minimal_env(env)
    env["TERM"] = "xterm-256color"
    env["COLORTERM"] = "truecolor"
    env["BLOBTERM"] = "1"
    env.pop("PROMPT_COMMAND", None)
    clean_frozen_env(env)
    nonce = secrets.token_hex(12)

    init_dir = tempfile.mkdtemp(prefix="blobterm_init_")
    os.chmod(init_dir, 0o700)
    files: list[str] = []

    if kind == "bash":
        rc = os.path.join(init_dir, "bashrc")
        with open(rc, "w", encoding="utf-8") as f:
            f.write(BASH_INIT.replace("@NONCE@", nonce))
        files.append(rc)
        argv = [path, "--rcfile", rc, "-i"]
    else:
        for name, body in ((".zshenv", ZSHENV), (".zshrc", ZSHRC)):
            p = os.path.join(init_dir, name)
            with open(p, "w", encoding="utf-8") as f:
                f.write(body.replace("@NONCE@", nonce))
            files.append(p)
        if "ZDOTDIR" in env:
            env["BLOBTERM_ORIG_ZDOTDIR"] = env["ZDOTDIR"]
        env["ZDOTDIR"] = init_dir
        env["BLOBTERM_INIT_DIR"] = init_dir
        argv = [path, "-i"]

    if sandbox is not None:
        from dataclasses import replace

        resolv = None
        if sandbox.network:
            from blobterm.sandbox import host_nameservers

            from blobterm.sandbox import firewall_rules

            servers = host_nameservers()
            resolv = os.path.join(init_dir, "resolv.conf")
            with open(resolv, "w", encoding="utf-8") as f:
                f.write("".join(f"nameserver {ns}\n" for ns in servers))
            firewall = os.path.join(init_dir, "firewall.nft")
            with open(firewall, "w", encoding="utf-8") as f:
                f.write(firewall_rules(servers))
        else:
            firewall = None
        spec = replace(sandbox, ro_paths=[*sandbox.ro_paths, init_dir], resolv_conf=resolv, firewall=firewall)
        argv = spec.wrap(argv, env)
    return ShellLaunch(argv=argv, env=env, init_dir=init_dir, shell_name=kind, nonce=nonce, files=files)
