"""Shell integration for BlobTerm (OSC 133 semantic prompts).

BlobTerm launches the user's shell with a small wrapper rc file that first
sources the user's normal configuration and then installs hooks emitting:

* ``ESC ] 133 ; A BEL``          – prompt starts
* ``ESC ] 133 ; B BEL``          – prompt ends (shell is waiting for input)
* ``ESC ] 133 ; C BEL``          – command output starts
* ``ESC ] 133 ; D ; <rc> BEL``   – command finished with exit code ``rc``
* ``ESC ] 7 ; file://host/path BEL`` – current working directory

The parser in :mod:`blobterm.osc_parser` turns these into Qt signals.
Only bash and zsh are supported; any other shell falls back to bash.
"""

from __future__ import annotations

import os
import shutil
import tempfile
from dataclasses import dataclass, field

BASH_INIT = r"""
# ---- BlobTerm bash integration (generated) ----
if [ -f /etc/bash.bashrc ]; then . /etc/bash.bashrc; fi
if [ -f "$HOME/.bashrc" ]; then . "$HOME/.bashrc"; fi

# BlobTerm draws its own input box: keep the in-terminal prompt minimal.
bind 'set enable-bracketed-paste off' 2>/dev/null
HISTCONTROL=ignorespace:ignoredups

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
    printf '\e]133;D;%s\a' "${__blobterm_rc:-0}"
    printf '\e]7;file://%s%s\a' "${HOSTNAME:-localhost}" "$(__blobterm_urlencode "$PWD")"
    PS1='\[\e]133;A\a\]$ \[\e]133;B\a\]'
    PS2=''
}

# PS0 is expanded after a command line is read, right before execution.
PS0='\e]133;C\a'
# Capture $? before any user PROMPT_COMMAND can clobber it.
PROMPT_COMMAND='__blobterm_rc=$?; '"${PROMPT_COMMAND:+$PROMPT_COMMAND; }"'__blobterm_precmd'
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
[ -f "$ZDOTDIR/.zprofile" ] && [[ -o login ]] && . "$ZDOTDIR/.zprofile"
[ -f "$ZDOTDIR/.zshrc" ] && . "$ZDOTDIR/.zshrc"

unset zle_bracketed_paste
autoload -Uz add-zsh-hook

__blobterm_precmd() {
    local rc=$?
    printf '\e]133;D;%s\a' "$rc"
    printf '\e]7;file://%s%s\a' "${HOST:-localhost}" "${PWD// /%20}"
    PS1=$'%{\e]133;A\a%}%# %{\e]133;B\a%}'
    PS2=''
    RPROMPT=''
}

__blobterm_preexec() {
    printf '\e]133;C\a'
}

# Run first so $? is still the command's exit status.
precmd_functions=(__blobterm_precmd ${precmd_functions:#__blobterm_precmd})
add-zsh-hook preexec __blobterm_preexec
export BLOBTERM=1
"""


@dataclass
class ShellLaunch:
    """Everything needed to spawn an integrated shell."""

    argv: list[str]
    env: dict[str, str]
    init_dir: str
    shell_name: str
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


def write_shell_init(shell: str | None = None, base_env: dict[str, str] | None = None) -> ShellLaunch:
    """Create a private init directory and return how to launch the shell."""
    path, kind = resolve_shell(shell)
    env = dict(base_env if base_env is not None else os.environ)
    env["TERM"] = "xterm-256color"
    env["COLORTERM"] = "truecolor"
    env["BLOBTERM"] = "1"
    env.pop("PROMPT_COMMAND", None)

    init_dir = tempfile.mkdtemp(prefix="blobterm_init_")
    os.chmod(init_dir, 0o700)
    files: list[str] = []

    if kind == "bash":
        rc = os.path.join(init_dir, "bashrc")
        with open(rc, "w", encoding="utf-8") as f:
            f.write(BASH_INIT)
        files.append(rc)
        argv = [path, "--rcfile", rc, "-i"]
    else:
        for name, body in ((".zshenv", ZSHENV), (".zshrc", ZSHRC)):
            p = os.path.join(init_dir, name)
            with open(p, "w", encoding="utf-8") as f:
                f.write(body)
            files.append(p)
        if "ZDOTDIR" in env:
            env["BLOBTERM_ORIG_ZDOTDIR"] = env["ZDOTDIR"]
        env["ZDOTDIR"] = init_dir
        env["BLOBTERM_INIT_DIR"] = init_dir
        argv = [path, "-i"]

    return ShellLaunch(argv=argv, env=env, init_dir=init_dir, shell_name=kind, files=files)
