#!/usr/bin/env python3
"""Boot one image at several RAM sizes; exercise its shell and optional runtime.
Uses QEMU snapshots and loopback-only forwarding; never modifies the disk image.
"""
import argparse
import json
import pathlib
import re
import socket
import subprocess
import time
import socketserver
import threading

class Echo(socketserver.BaseRequestHandler):
    def handle(self):
        self.request.settimeout(10)
        while data := self.request.recv(4096):
            self.request.sendall(data)


ROOT = pathlib.Path(__file__).resolve().parents[1]


def receive(sock, seconds):
    end = time.monotonic() + seconds
    data = bytearray()
    while time.monotonic() < end:
        try:
            chunk = sock.recv(65536)
        except socket.timeout:
            continue
        if not chunk:
            break
        data.extend(chunk)
    return bytes(data)


def run(ram, cpus, image, require_selftest, runtime=False):
    stem = ROOT / 'build' / f'lowmem-{ram}-{cpus}cpu'
    log = stem.with_suffix('.log')
    monitor = stem.with_suffix('.monitor')
    monitor.unlink(missing_ok=True)
    log.unlink(missing_ok=True)
    stem.with_suffix(".ppm").unlink(missing_ok=True)
    with socket.socket() as reserve:
        reserve.bind(('127.0.0.1', 0))
        port = reserve.getsockname()[1]
    command = [
        'qemu-system-i386', '-m', ram, '-smp', str(cpus),
        '-drive', f'file={image},format=raw,if=ide,snapshot=on',
        '-netdev', f'user,id=net0,hostfwd=tcp:127.0.0.1:{port}-:2323',
        '-device', 'rtl8139,netdev=net0', '-boot', 'order=c', '-vga', 'std',
        '-display', 'none', '-serial', 'none', '-no-reboot', '-no-shutdown',
        '-qmp', f'unix:{monitor},server=on,wait=off', '-debugcon', f'file:{log}',
    ]
    echo = socketserver.ThreadingTCPServer(('127.0.0.1', 0), Echo)
    echo.daemon_threads = True
    threading.Thread(target=echo.serve_forever, daemon=True).start()
    with stem.with_suffix('.stderr').open('w') as err:
        proc = subprocess.Popen(command, cwd=ROOT, stdout=err, stderr=err)
        try:
            deadline = time.monotonic() + 45
            while time.monotonic() < deadline:
                text = log.read_text(errors='replace') if log.exists() else ''
                assert 'KERNEL PANIC' not in text, text[-6000:]
                assert proc.poll() is None, f'QEMU exited: {proc.returncode}'
                if all(marker in text for marker in (
                    'terminal: spawned /bin/shell pid=',
                    'telnetd: listening on', 'DHCP Configured',
                    'exited status=0 /bin/rhai',
                )):
                    break
                time.sleep(.1)
            else:
                raise AssertionError(f'Boot timed out: {text[-6000:]}')
            if require_selftest:
                assert '[mem-test] PASS:' in text, 'Kernel memory selftest did not run'
            if cpus > 1:
                assert f'[smp] {cpus} processor(s) online' in text
            # A real remote shell, not just a boot log marker. Run several
            # commands and read the memory counters after startup has settled.
            with socket.create_connection(('127.0.0.1', port), timeout=5) as sock:
                sock.settimeout(.2)
                output = receive(sock, 1)
                if runtime:
                    for program, marker in [('runtime-smoke', 'RUNTIME_SHARED_HEAP_PASS'),
                                            ('runtime-c-smoke', 'RUNTIME_C_ABI_PASS'),
                                            ('libc-smoke', 'LIBC_FINI_PASS')]:
                        command = program + (f' {echo.server_address[1]}' if program in ('libc-smoke', 'runtime-smoke') else '')
                        sock.sendall((command+'\r\n').encode())
                        result = b''
                        deadline = time.monotonic()+30
                        while marker.encode() not in result and time.monotonic()<deadline:
                            result += receive(sock,.5)
                        output += result
                        stem.with_suffix('.telnet').write_bytes(output)
                        assert marker.encode() in result, result.decode(errors='replace')
                        if program == 'runtime-smoke':
                            assert b'RUNTIME_SHARED_FILE_IO_PASS' in result and b'RUNTIME_STD_TCP_PASS' in result, result.decode(errors='replace')
                        if program == 'libc-smoke':
                            assert b'LIBC_FULL_SMOKE_PASS' in result and b'LIBC_ATEXIT_PASS' in result and b'LIBC_FAIL' not in result, result.decode(errors='replace')
                sock.sendall(b'cat /proc/meminfo\r\n')
                output += receive(sock, 2)
                sock.sendall(b'echo LOWMEM_SHELL_OK\r\n')
                output += receive(sock, 1)
                decoded = output.decode(errors='replace')
                stem.with_suffix('.telnet').write_text(decoded)
                assert re.search(r'MemFree:\s+\d+ kB', decoded), decoded
                # The command is echoed once; its result must also be present.
                assert decoded.count('LOWMEM_SHELL_OK') >= 2, decoded
                sock.sendall(b'exit\r\n')
                receive(sock, .5)
            # Capture the visible VGA console for optional visual inspection.
            with socket.socket(socket.AF_UNIX) as mon:
                mon.settimeout(2)
                mon.connect(str(monitor))
                stream = mon.makefile('rwb')
                json.loads(stream.readline())  # QMP greeting
                for request in [
                    {'execute': 'qmp_capabilities'},
                    {'execute': 'screendump', 'arguments': {'filename': f'{stem}.ppm'}},
                ]:
                    stream.write(json.dumps(request).encode() + b'\n')
                    stream.flush()
                    while True:
                        reply = json.loads(stream.readline())
                        assert 'error' not in reply, reply
                        if 'return' in reply:
                            break
                assert stem.with_suffix('.ppm').stat().st_size > 1000
            text = log.read_text(errors='replace')
            assert 'KERNEL PANIC' not in text, text[-6000:]
            assert 'killed: page_fault' not in text, text[-6000:]
            free = re.search(r'MemFree:\s+(\d+) kB', decoded).group(1)
            checks = 'boot, GUI terminal, DHCP, telnet shell'
            if runtime:
                checks += ', shared Rust/C heap and C ABI'
            print(f'PASS RAM={ram} CPUs={cpus}: {checks}; free={free} KiB', flush=True)
        finally:
            echo.shutdown()
            echo.server_close()
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
            monitor.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--image', default='build/disk.img')
    parser.add_argument('--skip-kernel-selftest', action='store_true')
    parser.add_argument('--runtime', action='store_true')
    args = parser.parse_args()
    for ram, cpus in [('64M', 1), ('64M', 3), ('128M', 3), ('256M', 3), ('1G', 3)]:
        run(ram, cpus, args.image, not args.skip_kernel_selftest, args.runtime)


if __name__ == '__main__':
    main()
