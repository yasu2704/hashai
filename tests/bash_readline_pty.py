#!/usr/bin/env python3
"""Run an interactive Bash command file through a real PTY with a timeout."""

import os
import fcntl
import pty
import select
import signal
import subprocess
import sys
import termios
import time


PROGRESS_FRAME = "⠋".encode()
ACTION_READY = b"__HASHAI_BASH_READY__"


def main() -> int:
    if len(sys.argv) != 2:
        raise SystemExit("usage: bash_readline_pty.py COMMANDS_FILE")
    command_groups = open(sys.argv[1], "rb").read().split(b"\0")
    master, slave = pty.openpty()
    def controlling_tty() -> None:
        os.setsid()
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

    process = subprocess.Popen(
        [os.environ.get("HASHAI_BASH_BIN", "bash"), "--noprofile", "--norc", "-i"],
        stdin=slave,
        stdout=slave,
        stderr=slave,
        close_fds=True,
        preexec_fn=controlling_tty,
    )
    os.close(slave)
    os.set_blocking(master, False)
    shell_foreground_group = os.tcgetpgrp(master)
    progress = bytearray()
    trace = None
    trace_start = 0.0

    def elapsed_ms():
        return round(1000 * (time.monotonic() - trace_start))

    def release_after_progress(group_index: int) -> None:
        nonlocal trace, trace_start
        release = os.environ.get("HASHAI_PROGRESS_RELEASE_FILE")
        if release is None or group_index != 1:
            time.sleep(0.5)
            return
        deadline = time.monotonic() + 5
        if os.environ.get("HASHAI_PROGRESS_CANCEL") == "1":
            trace_start = deadline - 5
            trace = dict.fromkeys((
                "progress_ms", "fg", "fg_ms", "write_bytes", "write_ms",
                "ready_ms", "capture_ms", "end_fg", "end_isig", "end_vintr",
            ), "unknown")
        while PROGRESS_FRAME not in progress:
            if time.monotonic() >= deadline:
                raise RuntimeError("Bash did not display its transient progress frame")
            if not select.select([master], [], [], 0.1)[0]:
                continue
            try:
                output = os.read(master, 4096)
            except BlockingIOError:
                continue
            progress.extend(output)
            sys.stdout.buffer.write(output)
            sys.stdout.buffer.flush()
        if trace is not None:
            trace["progress_ms"] = elapsed_ms()
            while (fg := os.tcgetpgrp(master)) == shell_foreground_group:
                if time.monotonic() >= deadline:
                    raise RuntimeError("Hashai did not acquire the terminal foreground")
                time.sleep(0.01)
            trace["fg"] = fg
            trace["fg_ms"] = elapsed_ms()
            trace["write_bytes"] = os.write(master, b"\x03")
            trace["write_ms"] = elapsed_ms()
        else:
            with open(release, "xb"):
                pass
        tail = b""
        while ACTION_READY not in tail:
            if time.monotonic() >= deadline:
                raise RuntimeError("Bash callback did not complete after progress release")
            if not select.select([master], [], [], 0.1)[0]:
                continue
            output = os.read(master, 4096)
            sys.stdout.buffer.write(output)
            sys.stdout.buffer.flush()
            tail = (tail + output)[-4096:]
        if trace is not None:
            trace["ready_ms"] = elapsed_ms()
    try:
        time.sleep(0.1)  # Let Bash enter Readline before sourcing the binding.
        for index, commands in enumerate(command_groups):
            written = os.write(master, commands)
            if trace is not None and index == 2 and commands == b"\x01" and written == 1:
                trace["capture_ms"] = elapsed_ms()
            if index + 1 < len(command_groups):
                release_after_progress(index)
        deadline = time.monotonic() + 10
        while process.poll() is None:
            if time.monotonic() >= deadline:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
                raise RuntimeError("interactive Bash did not exit within 10 seconds")
            select.select([master], [], [], 0.1)
            try:
                output = os.read(master, 4096)
                sys.stdout.buffer.write(output)
                sys.stdout.buffer.flush()
            except OSError:
                pass
        return process.wait()
    finally:
        if trace is not None:
            # Observe the terminal only after the verdict, without changing it.
            failed = sys.exc_info()[0] is not None or process.returncode not in (None, 0)
            if failed:
                try:
                    trace["end_fg"] = os.tcgetpgrp(master)
                except OSError:
                    pass
                try:
                    attrs = termios.tcgetattr(master)
                    trace["end_isig"] = int(bool(attrs[3] & termios.ISIG))
                    intr = attrs[6][termios.VINTR]
                    trace["end_vintr"] = intr if isinstance(intr, int) else intr[0]
                except (OSError, termios.error, ValueError, IndexError, TypeError):
                    pass
            try:
                fields = " ".join(f"{k}={v}" for k, v in trace.items())
                print(f"hashai_cancel_trace bash_pid={process.pid} initial_fg={shell_foreground_group}"
                      f" failed={int(failed)} ready_in_progress={int(ACTION_READY in progress)} {fields}",
                      file=sys.stderr, flush=True)
            except (OSError, ValueError):
                pass
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
        os.close(master)


if __name__ == "__main__":
    raise SystemExit(main())
