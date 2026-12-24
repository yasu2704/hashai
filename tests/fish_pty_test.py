#!/usr/bin/env python3
import errno
import os
import pathlib
import sys
import unittest
from contextlib import ExitStack
from unittest.mock import Mock, mock_open, patch

sys.path.insert(0, str(pathlib.Path(__file__).parent))
from fish_pty import ProbeResponder, main, marker_seen, terminal_responses, write_all

class MarkerTests(unittest.TestCase):
    marker = b"__HASHAI_FISH_READY__"

    def test_marker_followed_by_prompt_is_detected(self):
        self.assertTrue(marker_seen(b"", self.marker + b"\r\n> ", self.marker)[0])

    def test_split_marker_is_detected(self):
        seen, tail = marker_seen(b"prefix __HASHAI_FISH_", b"READY__", self.marker)
        self.assertTrue(seen); self.assertEqual(tail, b"")

    def test_setup_echo_cannot_contain_complete_marker(self):
        setup = b"echo '__HASHAI_FISH_'READY__"
        self.assertNotIn(self.marker, setup)

    def test_action_wrapper_echo_cannot_contain_complete_marker(self):
        action = b"function done; echo '__HASHAI_FISH_'READY__; end"
        self.assertNotIn(self.marker, action)

    def test_split_marker_command_emits_exact_marker(self):
        import subprocess
        command = "echo '__HASHAI_FISH_'READY__"
        output = subprocess.run(
            [os.environ["HASHAI_FISH_BIN"], "--no-config", "-c", command],
            check=True, capture_output=True, text=True,
        )
        self.assertEqual(output.stdout, "__HASHAI_FISH_READY__\n")

    def test_selected_fish_binary_is_used(self):
        fish = os.environ["HASHAI_FISH_BIN"]
        self.assertIn("fish", pathlib.Path(fish).name)

    def test_terminal_probe_replies_are_deterministic(self):
        stream = b"\x1b[0c\x1b[?u\x1b]11;?\x1b\\\x1b[>0q\x1bP+q696e646e\x1b\\"
        replies = terminal_responses(stream)
        self.assertEqual(replies, [b"\x1b[?1;2c", b"\x1b[?0u", b"\x1b]11;rgb:0000/0000/0000\x1b\\", b"\x1bP>|hashai\x1b\\", b"\x1bP0+r696e646e\x1b\\"])

    def test_split_probe_replies_once(self):
        stream = b"\x1b[0c\x1bP+q696e646e\x1b\\"
        for point in range(len(stream) + 1):
            responder = ProbeResponder()
            actual = responder.responses(stream[:point]) + responder.responses(stream[point:])
            self.assertEqual(actual, [b"\x1b[?1;2c", b"\x1bP0+r696e646e\x1b\\"])

    def test_second_probe_wave_and_cpr_reply(self):
        responder = ProbeResponder()
        first = responder.responses(b"\x1b[0c\x1b]11;?")
        second = responder.responses(b"\x1b]11;?\x1b[6n\x1b[0c")
        self.assertEqual(first, [b"\x1b[?1;2c", b"\x1b]11;rgb:0000/0000/0000\x1b\\"])
        self.assertEqual(second, [b"\x1b[?1;2c", b"\x1b]11;rgb:0000/0000/0000\x1b\\", b"\x1b[1;1R"])

    def test_write_all_retries_eagain_and_partial_write(self):
        writes = [BlockingIOError(errno.EAGAIN, "again"), 1, 2]
        with patch("fish_pty.os.write", side_effect=writes), patch("fish_pty.select.select", return_value=([], [9], [])):
            write_all(9, b"abc")

    def test_terminal_replies_do_not_satisfy_marker(self):
        data = b"".join(terminal_responses(b"\x1b[c"))
        self.assertFalse(marker_seen(b"", data, self.marker)[0])

class InterruptProtocolTests(unittest.TestCase):
    """Exercise the driver's send/wait loop without scheduling a real shell."""

    def drive(self, *, interruptible=True, return_marker=True):
        trigger, capture = b"request\x18", b"\x14"
        setup_done = b"__HASHAI_FISH_SETUP_DONE__"
        done_chunks = [b"__HASHAI_FISH_WIDGET_", b"DONE__"]
        generic = b"__HASHAI_FISH_READY__"
        groups = [b"setup", trigger, capture] if interruptible else [b"setup" + trigger, capture]
        pending, delivered, captures = [], [], []
        clock = [0.0]

        def now():
            clock[0] += .01
            return clock[0]

        def write(_fd, data):
            if data == groups[0]:
                pending.append(generic + setup_done)
            elif data == trigger:
                # Both the echoed marker-generating command and stale setup are NOT a return.
                pending.append(b"echo '__HASHAI_FISH_'WIDGET_DONE__" + generic + setup_done)
                if return_marker:
                    pending.extend(done_chunks)
            elif data == capture:
                captures.append((clock[0], tuple(delivered)))
            return len(data)

        def read(*_):
            delivered.append(pending.pop(0))
            return delivered[-1]

        proc = Mock(pid=42)
        # Keep the child open past the old retry interval after a successful capture.
        proc.poll.side_effect = lambda: 0 if captures and clock[0] - captures[0][0] > .7 else None
        proc.wait.return_value = 0
        with ExitStack() as stack:
            def stub(name, **kw):
                return stack.enter_context(patch("fish_pty." + name, **kw))
            stack.enter_context(patch.dict(os.environ, {"HASHAI_PROGRESS_CANCEL": "1" if interruptible else "0",
                                                         "HASHAI_PROGRESS_RELEASE_FILE": ""}))
            stub("open", new=mock_open(read_data=b"\0".join(groups)), create=True)
            stub("sys.argv", new=["fish_pty.py", "fixture"])
            stub("sys.stdout", new=Mock())
            stub("TEST_TIMEOUT", new=2)
            stub("time.monotonic", side_effect=now)
            stub("pty.openpty", return_value=(10, 11))
            stub("subprocess.Popen", return_value=proc)
            for name in ("os.close", "os.set_blocking", "os.killpg", "wait_until_quiet"):
                stub(name)
            stub("os.write", side_effect=write)
            stub("os.read", side_effect=read)
            stub("select.select", side_effect=lambda *_: ([10] if pending else [], [], []))
            try:
                result = main()
            except RuntimeError as error:
                result = str(error)
        return captures, result

    def test_interrupt_waits_for_split_callback_return_and_captures_once(self):
        captures, result = self.drive()
        self.assertEqual(result, 0)
        self.assertTrue(captures)
        self.assertIn(b"DONE__", captures[0][1], "Ctrl-T was sent before the callback returned")
        self.assertEqual(len(captures), 1)

    def test_missing_callback_return_never_sends_capture(self):
        captures, result = self.drive(return_marker=False)
        self.assertEqual(captures, [])
        self.assertEqual(result, "Fish did not emit readiness marker")

    def test_noninterruptible_group_still_accepts_generic_ready(self):
        captures, result = self.drive(interruptible=False, return_marker=False)
        self.assertEqual(result, 0)
        self.assertEqual(len(captures), 1)
