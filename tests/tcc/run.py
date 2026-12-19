#!/usr/bin/env python3
"""In-OS TCC smoke test.

Pushes tests/tcc/*.c into a running Popug OS guest over telnet, compiles
them with /bin/tcc and checks the program output. The guest must already
be booted with telnetd reachable (hostfwd tcp::2323 -> guest :2323).

Note: the Popug shell detaches `cmd > file` by design (see shell help:
"redirect stdout and detach"), so exit codes are checked via the job
control notification "[N] Done (<status>) <cmd>" instead of $?.

Usage:
    python3 tests/tcc/run.py [--host 127.0.0.1] [--port 2323]

Exit code: 0 if every check passed.
"""

import argparse
import re
import socket
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent

# Each test: local source files pushed to explicit remote paths, then a
# compile line, a detached run line (stdout+stderr into one file) whose
# completion notification carries the exit code, and expected markers.
TESTS = [
    {
        "label": "hello",
        "sources": [("hello.c", "/tmp/th.c")],
        "compile": "/bin/tcc /tmp/th.c -o /tmp/th",
        "run": "/tmp/th > /tmp/th.out 2>&1",
        "out": "/tmp/th.out",
        "markers": ["tcc-ok", "Done (7) /tmp/th"],
    },
    {
        "label": "bignum",
        "sources": [("bignum.c", "/tmp/tb.c")],
        "compile": "/bin/tcc /tmp/tb.c -o /tmp/tb",
        "run": "/tmp/tb > /tmp/tb.out 2>&1",
        "out": "/tmp/tb.out",
        "markers": ["mul=121932631112635269", "udiv=366503875925", "Done (0) /tmp/tb"],
    },
    {
        "label": "multi",
        "sources": [("helper.c", "/tmp/tm1.c"), ("multi-main.c", "/tmp/tm2.c")],
        "compile": "/bin/tcc /tmp/tm1.c /tmp/tm2.c -o /tmp/tm",
        "run": "/tmp/tm > /tmp/tm.out 2>&1",
        "out": "/tmp/tm.out",
        "markers": ["Done (0) /tmp/tm"],
    },
]

CSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")


def recv_some(s, timeout=1.0):
    s.settimeout(timeout)
    data = b""
    try:
        while True:
            chunk = s.recv(4096)
            if not chunk:
                break
            data += chunk
    except socket.timeout:
        pass
    return data


def clean(data):
    """Flatten the telnet stream: drop CSI escapes and CRs, keep all text.

    The guest line editor redraws the prompt after every keystroke, so real
    output can be glued to redraw fragments; stripping escapes in place (not
    whole segments) keeps lines that tail a prompt redraw.
    """
    t = CSI_RE.sub("", data.decode(errors="replace"))
    lines = [ln.strip() for ln in t.replace("\r", "\n").split("\n")]
    return "\n".join(ln for ln in lines if ln)


class Guest:
    def __init__(self, host, port):
        self.s = socket.create_connection((host, port), timeout=30)
        # telnet negotiation replies: WILL SGA, WONT NAWS
        self.s.sendall(bytes([255, 251, 3]))
        self.s.sendall(bytes([255, 252, 31]))
        time.sleep(1)
        self.buf = bytearray(recv_some(self.s, 1))

    def send(self, cmd, gap=4.0):
        print(f">>> {cmd}", flush=True)
        self.s.sendall(cmd.encode() + b"\r")
        time.sleep(gap)
        self.buf.extend(recv_some(self.s, 0.5))

    def text(self):
        return clean(bytes(self.buf))

    def wait_for(self, pattern, timeout=25.0):
        """Collect stream data until `pattern` shows up."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            self.buf.extend(recv_some(self.s, 0.5))
            if pattern in self.text():
                return True
        return False

    def drain(self, quiet=8.0, max_wait=90.0):
        """Collect until the stream goes quiet.

        The guest line editor redraws on every keystroke, so the reply
        stream lags the commands by a growing backlog; a final drain makes
        sure late output (program results, "[N] Done" job notifications)
        arrives before we scan.
        """
        deadline = time.time() + max_wait
        last_data = time.time()
        while time.time() < deadline:
            chunk = recv_some(self.s, 1.0)
            if chunk:
                self.buf.extend(chunk)
                last_data = time.time()
            elif time.time() - last_data >= quiet:
                break

    def push_source(self, local_name, remote_name, gap=2.5):
        """Send a C file line-by-line via echo (the guest shell has no heredoc)."""
        lines = (HERE / local_name).read_text().splitlines()
        for i, line in enumerate(lines):
            op = ">" if i == 0 else ">>"
            # shell single quotes: escape embedded single quotes
            safe = line.replace("'", "'\\''")
            self.send(f"echo '{safe}' {op} {remote_name}", gap=gap)

    def close(self):
        self.s.close()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=2323)
    args = ap.parse_args()

    try:
        g = Guest(args.host, args.port)
    except OSError as e:
        print(f"cannot connect to {args.host}:{args.port}: {e}")
        print("is the guest running? (qemu hostfwd tcp::2323-:2323)")
        return 2

    for test in TESTS:
        paths = [r for _, r in test["sources"]]
        binary = test["compile"].rsplit("-o ", 1)[-1]
        g.send("rm -f " + " ".join(paths + [binary, test["out"]]), 2)
        for local, remote in test["sources"]:
            g.push_source(local, remote)
        g.send(test["compile"], 12)
        # detached run: give the program guest-side time to finish before the
        # cat; the "[N] Done (<status>)" notification and cat output may still
        # arrive late in the stream — the final drain collects them.
        g.send(test["run"], 8)
        g.send(f"cat {test['out']}", 6)

    g.send("echo TCC-TEST-DONE", 3)
    g.drain()
    g.close()

    text = g.text()
    print("=" * 60)
    failed = False
    for test in TESTS:
        for m in test["markers"]:
            ok = m in text
            failed |= not ok
            print(f"{test['label']}: {'PASS' if ok else 'FAIL'}: {m!r}")
    print("=" * 60)
    if "TCC-TEST-DONE" not in text:
        print("WARN: final marker not seen; output may be truncated")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())