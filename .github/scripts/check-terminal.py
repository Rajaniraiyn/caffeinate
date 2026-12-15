"""Check what caffeinate writes to a Unix terminal, and how signals end it.

Usage: check-terminal.py path/to/caffeinate
"""

import hashlib
import os
import pty
import re
import select
import signal
import sys
import time

TOKEN = "dummy-token-replace-me"
CTRL_C = b"\x03"


def run(argv, keys=(), term="xterm-256color", token=True, limit=10):
    """Run argv in a new terminal. After a second, type or signal each key."""
    pid, terminal = pty.fork()
    if pid == 0:
        os.environ["TERM"] = term
        os.environ.pop("OSC7577_TOKEN", None)
        if token:
            os.environ["OSC7577_TOKEN"] = TOKEN
        os.execvp(argv[0], argv)
    output, started, keys = b"", time.monotonic(), list(keys)
    status = None
    while status is None:
        elapsed = time.monotonic() - started
        if elapsed > limit:
            os.kill(pid, signal.SIGKILL)
        if elapsed > 1 and keys:
            key = keys.pop(0)
            if isinstance(key, bytes):
                os.write(terminal, key)
            else:
                os.kill(pid, key)
        done, result = os.waitpid(pid, os.WNOHANG)
        while select.select([terminal], [], [], 0.05)[0]:
            try:
                chunk = os.read(terminal, 65536)
            except OSError:
                break
            if not chunk:
                break
            output += chunk
        if done:
            status = os.waitstatus_to_exitcode(result)
    os.close(terminal)

    assert TOKEN.encode() not in output, "the token was printed"
    resume = []
    for body, mac in re.findall(rb"\x1b\]7577;(.*?):mac=(.*?)\x1b\\", output):
        expected = hashlib.sha256(body + b":" + TOKEN.encode()).hexdigest()
        assert mac.decode() == expected, "wrong mac"
        resume.append("argv" if b":argv=" in body else "clear")
    states = [state.decode() for state in re.findall(rb"7501;state=(\w+)", output)]
    return states, resume, status


exe = os.path.abspath(sys.argv[1])
shell = ["sh", "-c"]
finished = (["working", "done"], ["argv", "clear"], 0)
silent = ([], [], 0)
checks = {
    "timeout": (run([exe, "-t", "1"]), finished),
    "ended request": (run([exe, "--resume", "idle.until-1"]), finished),
    "ctrl-c": (
        run([exe], [CTRL_C]),
        (["working", "idle"], ["argv", "clear"], -signal.SIGINT),
    ),
    # The terminal is closing, so the resume command has to stay.
    "SIGHUP": (
        run([exe], [signal.SIGHUP]),
        (["working"], ["argv"], -signal.SIGHUP),
    ),
    "SIGTERM": (
        run([exe], [signal.SIGTERM]),
        (["working"], ["argv"], -signal.SIGTERM),
    ),
    "no token": (run([exe, "-t", "1"], token=False), (["working", "done"], [], 0)),
    "dumb terminal": (run([exe, "-t", "1"], term="dumb", token=False), silent),
    "redirected": (run([*shell, f"{exe} -t 1 2>/dev/null"]), silent),
    "watched process": (
        run([*shell, f"sleep 1 & {exe} -w $!"]),
        (["working", "done"], [], 0),
    ),
    "command": (run([exe, "-i", *shell, "exit 37"]), ([], [], 37)),
    "resumable command": (
        run([exe, "--resumable", *shell, 'test -z "$OSC7577_TOKEN" && exit 37']),
        ([], ["argv", "clear"], 37),
    ),
    "resumable command hangs up": (
        run([exe, "--resumable", *shell, "kill -HUP $$"]),
        ([], ["argv"], 128 + signal.SIGHUP),
    ),
    # A script's background job ignores SIGINT.
    "script job": (
        run([*shell, f"{exe} -t 3 & trap '' INT; wait $!"], [CTRL_C]),
        finished,
    ),
    "shell job": (run(["bash", "--norc", "-ic", f"{exe} -t 1 & wait"]), silent),
}
failed = 0
for name, (actual, expected) in checks.items():
    failed += actual != expected
    print("ok" if actual == expected else f"FAILED {actual}, not {expected}", "-", name)
sys.exit(failed != 0)
