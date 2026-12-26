"""PTY engine: runs the integrated shell and streams its output to Qt."""

from __future__ import annotations

import fcntl
import os
import select
import shutil
import signal
import struct
import threading
import subprocess
import termios
import time
import warnings
from typing import Optional

from PySide6.QtCore import QObject, QSocketNotifier, QThread, QTimer, Signal

from .shell_init import ShellLaunch, write_shell_init


MAX_PENDING_CHUNKS = 16  # backpressure: chunks emitted but not yet handled by the GUI


class _ReaderThread(QThread):
    data = Signal(bytes)
    eof = Signal()

    def __init__(self, fd: int, wake_fd: int, parent: Optional[QObject] = None) -> None:
        super().__init__(parent)
        self._fd = fd
        self._wake_fd = wake_fd
        self.credits = threading.Semaphore(MAX_PENDING_CHUNKS)
        self.stopping = threading.Event()

    def run(self) -> None:
        while True:
            try:
                ready, _, _ = select.select([self._fd, self._wake_fd], [], [])
            except InterruptedError:
                continue
            except OSError:
                break
            if self._wake_fd in ready:
                break
            try:
                chunk = os.read(self._fd, 65536)
            except InterruptedError:
                continue
            except OSError:  # EIO: slave side closed (shell exited)
                break
            if not chunk:
                break
            # Wait until the GUI has caught up, so a flood of output (``yes``)
            # can't grow the event queue without bound or starve Ctrl+C.
            while not self.credits.acquire(timeout=0.1):
                if self.stopping.is_set():
                    return
            self.data.emit(chunk)
        self.eof.emit()


class PtyEngine(QObject):
    """Owns the shell process and its pseudo-terminal.

    Signals
    -------
    data_received(bytes) – raw output from the shell
    shell_exited(int)    – the shell process ended (exit status)
    error_occurred(str)  – the shell could not be started / written to
    started()            – a (new) shell is running
    """

    data_received = Signal(bytes)
    shell_exited = Signal(int)
    error_occurred = Signal(str)
    started = Signal()

    def __init__(self, shell: Optional[str] = None, cwd: Optional[str] = None,
                 parent: Optional[QObject] = None, sandbox=None) -> None:
        super().__init__(parent)
        self.shell = shell
        self.sandbox = sandbox  # blobterm.sandbox.SandboxSpec or None
        self.cwd = os.path.abspath(cwd or os.getcwd())
        self.rows, self.cols = 24, 100
        self._pid: Optional[int] = None
        self._fd: Optional[int] = None
        self._reader: Optional[_ReaderThread] = None
        self._wake_r: Optional[int] = None
        self._wake_w: Optional[int] = None
        self._launch: Optional[ShellLaunch] = None
        self._stopping = False
        self._proc: Optional[subprocess.Popen] = None
        self._pidfd: Optional[int] = None
        self._exit_notifier: Optional[QSocketNotifier] = None
        self._exit_status: Optional[int] = None
        self._exit_reported = False
        self.nonce: Optional[str] = None

    # -- lifecycle --------------------------------------------------------
    @property
    def running(self) -> bool:
        return self._pid is not None

    @property
    def shell_name(self) -> str:
        return self._launch.shell_name if self._launch else "bash"

    @property
    def pid(self) -> Optional[int]:
        return self._pid

    def start(self) -> None:
        if self._pid is not None:
            return
        try:
            self._launch = write_shell_init(self.shell, sandbox=self.sandbox)
            master, slave = os.openpty()
        except (OSError, RuntimeError) as exc:
            self.error_occurred.emit(f"could not start shell: {exc}")
            return
        self._set_winsize(master)
        argv, env = self._launch.argv, self._launch.env
        cwd = self.cwd if os.path.isdir(self.cwd) else os.path.expanduser("~")

        pid = self._spawn(argv, env, cwd, slave)
        if pid is None:
            os.close(master)
            os.close(slave)
            self._release()
            return
        # ---- parent ----
        os.close(slave)
        self._pid, self._fd = pid, master
        self.nonce = self._launch.nonce
        self._stopping = False
        self._exit_status = None
        self._exit_reported = False
        self._wake_r, self._wake_w = os.pipe()
        self._reader = _ReaderThread(master, self._wake_r)
        self._reader.data.connect(self._on_data)
        self._reader.eof.connect(self._on_eof)
        self._reader.start()
        self._watch_child(pid)
        self.started.emit()

    def _watch_child(self, pid: int) -> None:
        """Notice the shell exiting even if a background job keeps the PTY open."""
        try:
            self._pidfd = os.pidfd_open(pid)
        except (AttributeError, OSError):
            self._pidfd = None
            return
        self._exit_notifier = QSocketNotifier(self._pidfd, QSocketNotifier.Type.Read, self)
        self._exit_notifier.activated.connect(self._on_child_exit)

    def _on_data(self, chunk: bytes) -> None:
        reader = self.sender()
        try:
            self.data_received.emit(chunk)
        finally:
            if isinstance(reader, _ReaderThread):
                reader.credits.release()

    def _spawn(self, argv: list[str], env: dict, cwd: str, slave: int) -> Optional[int]:
        """Start *argv* as session leader with *slave* as controlling tty."""
        setsid = shutil.which("setsid")
        if setsid:
            # util-linux ``setsid --ctty`` avoids fork() in this threaded process.
            try:
                self._proc = subprocess.Popen(
                    [setsid, "--ctty", *argv], stdin=slave, stdout=slave, stderr=slave,
                    cwd=cwd, env=env, close_fds=True,
                    restore_signals=True,
                )
                return self._proc.pid
            except OSError as exc:
                self.error_occurred.emit(f"could not start {argv[0]}: {exc}")
                return None
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", DeprecationWarning)
            pid = os.fork()
        if pid == 0:  # ---- child: only exec-safe calls ----
            try:
                os.login_tty(slave)
                os.chdir(cwd)
                signal.signal(signal.SIGINT, signal.SIG_DFL)
                os.execve(argv[0], argv, env)
            except BaseException:
                os._exit(127)
        self._proc = None
        return pid

    def discard_init_files(self) -> None:
        """The shell has read its rc files; remove them early."""
        if self._launch is not None:
            self._launch.cleanup()

    def stop(self) -> None:
        """Terminate the shell (if running) and release all resources."""
        if self._pid is None:
            self._release()
            return
        self._stopping = True
        pid = self._pid
        for sig in (signal.SIGHUP, signal.SIGTERM):
            try:
                os.kill(pid, sig)
            except ProcessLookupError:
                break
        self._stop_reader()
        status = self._reap(pid, block_timeout=1.0)
        if status is None:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            self._reap(pid, block_timeout=1.0)
        self._pid = None
        self._release()

    def restart(self) -> None:
        self.stop()
        self.start()

    # -- io ------------------------------------------------------------------
    def write(self, data: bytes) -> None:
        if self._fd is None:
            self.error_occurred.emit("shell is not running")
            return
        view = memoryview(bytes(data))
        try:
            while view:
                try:
                    n = os.write(self._fd, view)
                except InterruptedError:
                    continue
                except BlockingIOError:
                    select.select([], [self._fd], [], 1.0)
                    continue
                view = view[n:]
        except OSError as exc:
            self.error_occurred.emit(f"write failed: {exc}")

    def send_interrupt(self) -> None:
        """Ctrl+C: let the tty line discipline signal the foreground job."""
        if self._fd is not None:
            self.write(b"\x03")

    send_sigint = send_interrupt

    def send_eof(self) -> None:
        if self._fd is not None:
            self.write(b"\x04")

    def foreground_is_shell(self) -> bool:
        """True when no child job owns the terminal."""
        if self._fd is None or self._pid is None:
            return True
        try:
            return os.tcgetpgrp(self._fd) == os.getpgid(self._pid)
        except OSError:
            return True

    def resize(self, rows: int, cols: int) -> None:
        rows, cols = max(2, int(rows)), max(10, int(cols))
        if (rows, cols) == (self.rows, self.cols):
            return
        self.rows, self.cols = rows, cols
        if self._fd is not None:
            self._set_winsize(self._fd)

    # -- internals -----------------------------------------------------------
    def _set_winsize(self, fd: int) -> None:
        try:
            fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", self.rows, self.cols, 0, 0))
        except OSError:
            pass

    def _on_child_exit(self) -> None:
        if self._exit_notifier is not None:
            self._exit_notifier.setEnabled(False)
        if self._stopping or self._pid is None:
            return
        self._exit_status = self._reap(self._pid, block_timeout=0.5)
        # Give the reader a moment to deliver the shell's last output.
        QTimer.singleShot(150, self._finish_exit)

    def _on_eof(self) -> None:
        if self._stopping or self._pid is None:
            return
        if self._exit_status is None:
            status = self._reap(self._pid, block_timeout=0.0 if self._pidfd is not None else 2.0)
            if status is None:
                return  # still running (e.g. it closed its tty); the pidfd will fire
            self._exit_status = status
        self._finish_exit()

    def _finish_exit(self) -> None:
        if self._exit_reported or self._stopping or self._pid is None:
            return
        self._exit_reported = True
        status = self._exit_status
        self._pid = None
        self._release()
        self.shell_exited.emit(-1 if status is None else os.waitstatus_to_exitcode(status))

    @staticmethod
    def _reap(pid: int, block_timeout: float) -> Optional[int]:
        deadline = time.monotonic() + block_timeout
        while True:
            try:
                done, status = os.waitpid(pid, os.WNOHANG)
            except ChildProcessError:  # already reaped
                return 0
            if done:
                return status
            if time.monotonic() >= deadline:
                return None
            time.sleep(0.02)

    def _stop_reader(self) -> None:
        if self._reader is not None:
            self._reader.stopping.set()
            if self._wake_w is not None:
                try:
                    os.write(self._wake_w, b"x")
                except OSError:
                    pass
            if self._reader.isRunning() and QThread.currentThread() is not self._reader:
                self._reader.wait(2000)

    def _release(self) -> None:
        self._stop_reader()
        if self._reader is not None:
            try:
                self._reader.data.disconnect()
                self._reader.eof.disconnect()
            except (RuntimeError, TypeError):
                pass
            self._reader.deleteLater()
        self._reader = None
        if self._exit_notifier is not None:
            self._exit_notifier.setEnabled(False)
            self._exit_notifier.deleteLater()
            self._exit_notifier = None
        for name in ("_fd", "_wake_r", "_wake_w", "_pidfd"):
            fd = getattr(self, name)
            if fd is not None:
                try:
                    os.close(fd)
                except OSError:
                    pass
                setattr(self, name, None)
        if self._launch is not None:
            self._launch.cleanup()
            self._launch = None
        if self._proc is not None and self._pid is None:
            # We reap with waitpid() ourselves; tell Popen so it won't try again.
            if self._proc.returncode is None:
                self._proc.returncode = 0
            self._proc = None
