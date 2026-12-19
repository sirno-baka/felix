#!/usr/bin/env python3
"""In-guest zerostack smoke tests over telnet.

Covers the main parts of the PopugOS zerostack build:

  T0  binary presence
  T1  CLI parsing + runtime init (--help)
  T2  default config: openai-compatible gateway preconfigured, no key
  T3  full LLM round trip: guest -> slirp -> host LAN -> local gateway
      (headless `-p` mode against http://192.168.1.54:9980/v1)
  T4  TUI boot: first startup opens the setup wizard; verifies the
      narrowed provider list renders and Ctrl+C exits cleanly (exercises
      the popugos crossterm raw-mode + mio event source)
  T5  main TUI + /provider picker (needs a config file so the wizard
      does not open)

The guest must already be booted with telnetd reachable
(hostfwd tcp::2323 -> guest :2323) and the host must be able to reach
the gateway at 192.168.1.54:9980 (slirp forwards guest TCP through it).

Recommended QEMU launch (verified stable on host QEMU 6.2; the
`-smp 8 -m 1280M -vga std` combination used by `make run` intermittently
SIGSEGVs the host emulator inside a TCG vCPU thread — memory_region_
access_valid — so keep the default single vCPU for testing):

    qemu-system-i386 \
      -drive file=build/disk.img,index=0,media=disk,format=raw,if=ide,snapshot=on \
      -boot order=c \
      -netdev user,id=net0,hostfwd=tcp:127.0.0.1:2323-:2323 \
      -device e1000e,netdev=net0,mac=52:54:00:12:34:56 \
      -device pci-ohci,id=ohci \
      -display none -no-reboot -no-shutdown \
      -debugcon file:/tmp/opencode/zs-guest-dbgcon.log

Usage:
    python3 tests/zerostack/run.py [--host 127.0.0.1] [--port 2323]

Exit code: 0 if every check passed.
"""

import argparse
import re
import socket
import sys
import time

# The model served by the local gateway (see src/config/load.rs in
# zerostack: LOCAL_GATEWAY_DEFAULT_MODEL).
GATEWAY_MODEL = "models/UD-Q4_K_XL/Qwen4-35B-A3B-UD-Q4_K_XL-00001-of-00002.gguf"

CSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
# TUIs also emit OSC (window title) and single-char escapes; strip the
# ones that would glue marker text together.
OSC_RE = re.compile(r"\x1b\][0-9;]*[^\x07\x1b]*(\x07|\x1b\\)?")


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
    """Flatten the telnet stream: drop escapes and CRs, keep all text."""
    t = OSC_RE.sub("", data.decode(errors="replace"))
    t = CSI_RE.sub("", t)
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

    def text(self):
        return clean(bytes(self.buf))

    def wait_for(self, pattern, timeout=60.0):
        """Collect stream data until `pattern` shows up."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            self.buf.extend(recv_some(self.s, 0.5))
            if pattern in self.text():
                return True
        return False

    def send(self, cmd, gap=3.0):
        print(f">>> {cmd}", flush=True)
        self.s.sendall(cmd.encode() + b"\r")
        time.sleep(gap)
        self.buf.extend(recv_some(self.s, 0.5))

    def send_raw(self, data, gap=0.3):
        """Send raw bytes (TUI keystrokes) with a per-byte delay."""
        for b in data:
            self.s.sendall(bytes([b]))
            time.sleep(gap)
        self.buf.extend(recv_some(self.s, 0.5))

    def echo_check(self, marker, timeout=30.0):
        """Run `echo MARKER` in the shell and wait for it (proves the
        shell prompt is back, i.e. a foreground program exited)."""
        self.buf.clear()
        self.send(f"echo {marker}", gap=0.5)
        return self.wait_for(marker, timeout)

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

    results = []

    def record(name, ok, detail=""):
        results.append((name, ok))
        print(f"[{'PASS' if ok else 'FAIL'}] {name} {detail}", flush=True)

    try:
        # let the shell settle
        g.buf.clear()
        time.sleep(1)
        g.buf.extend(recv_some(g.s, 0.5))

        # ---- T0: binary present ----------------------------------------
        g.buf.clear()
        g.send("ls -l /bin/zerostack", gap=1.0)
        ok = g.wait_for("zerostack", 15)
        record("T0 binary present", ok)
        if not ok:
            return finish(results)

        # NOTE on timing: exec'ing the 7.3 MB static binary from the emulated
        # IDE took ~90-120 s cold in earlier runs, so every phase that starts
        # zerostack gets a generous timeout.

        # ---- T1: CLI ----------------------------------------------------
        g.buf.clear()
        g.send("/bin/zerostack --help", gap=1.0)
        ok = g.wait_for("Usage: zerostack", 300)
        record("T1 --help renders usage", ok)
        if ok:
            g.echo_check("T1_DONE")
        g.buf.clear()

        # ---- T2: default config ----------------------------------------
        g.buf.clear()
        g.send("/bin/zerostack --print-config", gap=1.0)
        ok1 = g.wait_for("openai-compatible", 300)
        ok2 = ok1 and "192.168.1.54:9980" in g.text()
        record("T2 default config (openai-compatible + gateway URL)", ok1 and ok2,
               "" if ok1 else "(provider name missing)")
        if ok1:
            g.echo_check("T2_DONE")
        g.buf.clear()

        # ---- T4: TUI setup wizard (first startup) -----------------------
        # Runs before T3 so the wizard sees a pristine config; the wizard
        # exercises raw mode + the popugos event source end to end.
        g.buf.clear()
        g.send("/bin/zerostack", gap=1.0)
        ok_title = g.wait_for("ZEROSTACK SETUP", 300)
        ok_list = ok_title and g.wait_for("openai-compatible", 60)
        ok_router = ok_list and "openrouter" in g.text()
        record("T4 setup wizard renders provider list", ok_title and ok_list and ok_router,
               "" if ok_router else f"(title={ok_title} list={ok_list})")
        # Ctrl+C must quit the wizard (raw mode clears ISIG, so the app
        # sees it as a key event) and return the shell.
        g.send_raw(b"\x03", gap=0.2)
        ok_exit = g.echo_check("T4_EXIT_OK", timeout=120)
        record("T4 Ctrl+C exits TUI", ok_exit)
        g.buf.clear()

        # ---- T3: headless LLM round trip --------------------------------
        g.buf.clear()
        prompt = "Reply with exactly: popug-ok"
        g.send(f"/bin/zerostack -p --pure-stdout '{prompt}'", gap=1.0)
        # The echoed command line itself contains the marker — drop everything
        # received so far, then wait for the model's actual reply.
        time.sleep(3)
        g.buf.extend(recv_some(g.s, 0.5))
        g.buf.clear()
        ok = g.wait_for("popug-ok", 600)
        record("T3 LLM round trip via local gateway", ok,
               "" if ok else "(no 'popug-ok' within 600s)")
        if ok:
            g.echo_check("T3_DONE")
        g.buf.clear()

        # ---- T5: main TUI + /provider picker ----------------------------
        # Write a config file so first-startup is over and the main TUI
        # opens instead of the wizard. The kernel's ext2 mkdir is now
        # recursive (mkdir -p semantics), plain mkdir suffices; the shell
        # itself has no option parsing.
        cfg = "/home/user/.config/zerostack/config.toml"
        g.send(f"mkdir /home/user/.config/zerostack", gap=1.0)
        g.send(f"echo 'provider = \"openai-compatible\"' > {cfg}", gap=1.0)
        g.send(f"echo 'model = \"{GATEWAY_MODEL}\"' >> {cfg}", gap=1.0)
        g.send("echo '' >> " + cfg, gap=1.0)
        g.send("echo '[custom_providers.openai-compatible]' >> " + cfg, gap=1.0)
        g.send("echo 'provider_type = \"openai\"' >> " + cfg, gap=1.0)
        g.send("echo 'base_url = \"http://192.168.1.54:9980/v1\"' >> " + cfg, gap=1.0)
        g.send("echo 'api_style = \"completions\"' >> " + cfg, gap=1.0)

        g.buf.clear()
        g.send("/bin/zerostack", gap=1.0)
        # Main TUI draws the welcome quickstart block on first paint.
        ok_boot = g.wait_for("zerostack Quickstart", 300)
        # Open the provider picker: "/provider " + first char.
        g.send_raw(b"/provider o", gap=0.35)
        ok_picker = g.wait_for("openai-compatible", 120)
        record("T5 main TUI + provider picker", ok_boot and ok_picker,
               "" if ok_picker else f"(boot={ok_boot} picker={ok_picker})")
        g.send_raw(b"\x1b", gap=0.3)   # Esc closes the picker
        # The main TUI treats the first Ctrl+C as "discard the non-empty
        # draft" (/provider o is still in the buffer); a second one quits.
        g.send_raw(b"\x03", gap=1.0)
        g.send_raw(b"\x03", gap=1.0)
        ok_exit = g.echo_check("T5_EXIT_OK", timeout=120)
        record("T5 exits cleanly", ok_exit)
    finally:
        g.close()

    return finish(results)


def finish(results):
    failed = [n for n, ok in results if not ok]
    print()
    if failed:
        print(f"FAILED: {', '.join(failed)}")
        return 1
    print(f"ALL {len(results)} CHECKS PASSED")
    return 0


if __name__ == "__main__":
    sys.exit(main())
