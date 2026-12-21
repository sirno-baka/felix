#!/usr/bin/env python3
"""Exercise real PS/2 or USB input through inputd and WM in a snapshot QEMU.
No host input injection; all events target the private test VM's QMP socket.
"""
import argparse, json, pathlib, re, socket, subprocess, time
ROOT = pathlib.Path(__file__).resolve().parents[2]
p = argparse.ArgumentParser()
p.add_argument('--image', default='build/input-test.img')
p.add_argument('--usb', action='store_true')
p.add_argument('--ram', default='64M')
a = p.parse_args()
stem = ROOT / 'build' / ('input-usb' if a.usb else 'input-ps2')
monitor = str(stem)+'.qmp'
pathlib.Path(monitor).unlink(missing_ok=True)
log = pathlib.Path(str(stem)+'.log')
log.unlink(missing_ok=True)
with socket.socket() as reserve:
    reserve.bind(('127.0.0.1', 0)); port = reserve.getsockname()[1]
cmd = ['qemu-system-i386', '-m', a.ram, '-smp', '1', '-drive', f'file={ROOT/a.image},format=raw,if=ide,snapshot=on',
       '-netdev', f'user,id=n,hostfwd=tcp:127.0.0.1:{port}-:2323', '-device', 'rtl8139,netdev=n',
       '-display', 'none', '-vga', 'std', '-serial', 'none', '-no-reboot', '-no-shutdown',
       '-qmp', f'unix:{monitor},server=on,wait=off', '-debugcon', f'file:{log}']
if a.usb: cmd += ['-device', 'pci-ohci,id=ohci', '-device', 'usb-kbd,bus=ohci.0,id=kbd', '-device', 'usb-mouse,bus=ohci.0,id=mouse']
transcript = bytearray()
def receive(s, seconds=.4):
    out = bytearray(); end = time.monotonic()+seconds
    while time.monotonic()<end:
        try: chunk=s.recv(65536)
        except socket.timeout: continue
        if not chunk: break
        out.extend(chunk)
    transcript.extend(out)
    return bytes(out)
def shell():
    s=socket.create_connection(('127.0.0.1',port),timeout=5);s.settimeout(.1);receive(s);return s
def command(s, text, delay=.5):
    s.sendall(text.encode()+b'\r\n');return receive(s,delay)
proc=subprocess.Popen(cmd,stdout=open(str(stem)+'.stdout','w'),stderr=open(str(stem)+'.stderr','w'))
try:
    deadline=time.monotonic()+50
    while time.monotonic()<deadline:
        text=log.read_text(errors='replace') if log.exists() else ''
        if 'inputd: keyboard and pointer service ready' in text and 'telnetd: listening' in text and 'terminal: spawned /bin/bash' in text and 'DHCP Configured' in text: break
        assert proc.poll() is None, 'QEMU exited'
        time.sleep(.1)
    else: raise AssertionError('boot timeout: '+text[-5000:])
    time.sleep(1)
    mon=socket.socket(socket.AF_UNIX);mon.connect(monitor);stream=mon.makefile('rwb');stream.readline()
    def qmp(name, args=None):
        stream.write(json.dumps({'execute':name, 'arguments':args or {}}).encode()+b'\n');stream.flush()
        while True:
            reply=json.loads(stream.readline())
            if 'error' in reply: raise AssertionError(reply)
            if 'return' in reply: return reply['return']
    qmp('qmp_capabilities')
    def key(*codes):
        qmp('send-key',{'keys':[{'type':'qcode','data':c} for c in codes], 'hold-time':30});time.sleep(.07)
    chars={' ':'spc','/':'slash','-':'minus','.':'dot','\n':'ret','>':('shift','dot'),'_':('shift','minus')}
    def type_text(text):
        for c in text:
            code=chars.get(c,c)
            key(*(code if isinstance(code,tuple) else (code,)))
    control=shell()
    assert b'us' in command(control,'keymap current')
    type_text('echo ');key('alt','shift');type_text('qwe');key('alt','shift');type_text(' > /tmp/input-utf8\n')
    out=command(control,'cat /tmp/input-utf8')
    assert 'йцу'.encode() in out, ('terminal UTF-8 failed',out)
    print('PASS terminal UTF-8 through keyboard -> inputd -> WM -> PTY -> Bash',flush=True)
    # A separate witness receives physical, text and pointer events and checks
    # that ordinary applications cannot open the privileged channels.
    out=command(control,'input-probe > /tmp/input-probe.log &',1)
    class Probe: pass
    probe=Probe()
    original_receive=receive
    probe_offset=0
    def receive(s, seconds=.4):
        global probe_offset
        if s is not probe: return original_receive(s,seconds)
        time.sleep(seconds)
        data=command(control,'cat /tmp/input-probe.log',.2)
        lines=data.split(b'[input-probe] ')[1:]
        records=b''.join(b'[input-probe] '+line.split(b'\r\n')[0]+b'\n' for line in lines)
        new=records[probe_offset:];probe_offset=len(records);return new
    out=receive(probe)
    assert b'[input-probe] ready' in out,out
    assert out.count(b'[input-probe] denied') == 2,out
    key('q');out=receive(probe)
    assert b"Text('q')" in out,out
    key('alt','shift');key('q');out=receive(probe)
    assert "Text('й')".encode() in out,out
    key('ctrl','c');out=receive(probe)
    assert b'KeyDown' in out and b"Text(" not in out,out
    key('alt','shift')
    # Move from the centered cursor to inside the probe, exercise every boot
    # mouse button. QEMU's relative values are guest-device independent.
    width,height=map(int,re.search(r'\[FB\] (\d+)x(\d+)',log.read_text()).groups())
    dx,dy=200-width//2,200-height//2
    while dx or dy:
        x=max(-100,min(100,dx));y=max(-100,min(100,dy));dx-=x;dy-=y
        qmp('input-send-event', {'events':[{'type':'rel','data':{'axis':'x','value':x}}, {'type':'rel','data':{'axis':'y','value':y}}]})
        time.sleep(.04)
    time.sleep(.15);receive(probe)
    for button,label in [('left',b'Left'),('right',b'Right'),('middle',b'Middle')]:
        qmp('input-send-event',{'events':[{'type':'btn','data':{'button':button,'down':True}}]});time.sleep(.1)
        qmp('input-send-event',{'events':[{'type':'btn','data':{'button':button,'down':False}}]});out=receive(probe)
        assert b'MouseDown' in out and b'MouseUp' in out and label in out,(button,out)
    print('PASS physical/text separation, EN/RU, Ctrl+C, pointer buttons, access restrictions',flush=True)
    text=log.read_text(errors='replace');pid=re.findall(r'init: started pid=(\d+) mode=respawn /bin/inputd',text)[-1]
    command(control,'kill -9 '+pid,1)
    text=log.read_text(errors='replace');pids=re.findall(r'init: started pid=(\d+) mode=respawn /bin/inputd',text)
    assert len(pids)>=2 and pids[-1]!=pid,text[-2000:]
    receive(probe);key('q');out=receive(probe)
    assert b"Text('q')" in out,out
    print('PASS inputd crash and init respawn',flush=True)
    if a.usb:
        qmp('device_del',{'id':'kbd'});time.sleep(.5)
        qmp('device_add',{'driver':'usb-kbd','bus':'ohci.0','id':'kbd2'});time.sleep(1)
        receive(probe);key('q');out=receive(probe)
        assert b"Text('q')" in out,out
        print('PASS USB keyboard hot-unplug/replug',flush=True)
    qmp('screendump',{'filename':str(stem)+'.ppm'})
    command(control,'cat /proc/meminfo')
    text=log.read_text(errors='replace')
    assert 'KERNEL PANIC' not in text and 'killed: page_fault' not in text,text[-5000:]
    print('PASS', 'USB' if a.usb else 'PS/2', a.ram,flush=True)
finally:
    pathlib.Path(str(stem)+'.telnet').write_bytes(transcript)
    proc.terminate()
    try:proc.wait(timeout=5)
    except subprocess.TimeoutExpired:proc.kill();proc.wait()
