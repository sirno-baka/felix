# Zerostack setup regression

Build the sibling zerostack checkout with its `popugos` toolchain:

```sh
cd ../zerostack
cargo install --path . --debug --locked --root /tmp/zerostack-install
cd ../felix
make image
python3 tests/zerostack/run.py --image build/disk.img
```

`zerostack-bundle` uses the debug binary by default. Override
`ZEROSTACK_PROFILE` or `ZEROSTACK_BIN` if needed. The test copies the disk,
starts its own QEMU with single-threaded TCG, and uses localhost port 2423
(`--port` overrides it). It terminates that VM on success or failure.

The test opens provider details, navigates back, repeats the sequence three
times, and exits with Ctrl+C. Keystrokes are separated by pauses so input
already buffered by crossterm cannot hide lost Mio readiness notifications.
It also splits an arrow sequence after ESC[. No settings are changed or saved.

Before the fix, the test timed out entering the first provider after opening
Manage Providers. PopugOS Mio disarms a delivered readiness class; crossterm's
direct file descriptor reads do not pass through Mio's automatic rearming.
The backend now explicitly rearms after each notification and performs one
read per notification. Internal registration wakeups are not treated as
timeouts, and EOF/terminal read errors propagate instead of spinning.

This verifies the setup input path over a PTY/telnet connection. It does not
verify provider requests, saving settings, or graphical terminal rendering.
