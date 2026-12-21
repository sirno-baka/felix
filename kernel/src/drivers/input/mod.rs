//! Bounded physical input stream. IRQs only enqueue; policy runs in inputd.
//! An init-granted PID capability gates raw reads and global dispatch writes.
use popugos_input::*;
use crate::sync::mutex::Mutex;
use core::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use interrupt_sync::without_interrupts;

const CAP: usize = 256;
const DEVICES: usize = 32;
const EMPTY: RawEvent = RawEvent { version: VERSION, sequence: 0, session: 0,
    kind: RESET, device: 0, code: 0, action: 0, x: 0, y: 0, wheel: 0,
    buttons: 0, keys: [0; 8] };
#[derive(Clone, Copy)]
struct Queued { raw: RawEvent, focus: u32 }
const EMPTY_Q: Queued = Queued { raw: EMPTY, focus: 0 };
struct Core {
    queue: [Queued; CAP], head: usize, len: usize,
    keys: [[u32; 8]; DEVICES], buttons: [u32; DEVICES],
    sequence: u32, session: u32, owner: i32,
    pending: [Queued; 32], pending_len: usize, since: u64, layout: u32,
}
// Pointer events are drained by the kernel bottom half, not inputd.
struct PointerQueue { events: [RawEvent; CAP], head: usize, len: usize }
static POINTER_QUEUE: Mutex<PointerQueue> = Mutex::new(PointerQueue { events: [EMPTY; CAP], head: 0, len: 0 });
impl PointerQueue {
    fn push(&mut self, e: RawEvent) {
        if self.len != 0 {
            let last = &mut self.events[(self.head + self.len - 1) % CAP];
            if last.buttons == e.buttons && last.wheel == 0 && e.wheel == 0 {
                last.x = last.x.saturating_add(e.x); last.y = last.y.saturating_add(e.y); return;
            }
        }
        if self.len == CAP { self.head = 0; self.len = 0; }
        self.events[(self.head + self.len) % CAP] = e; self.len += 1;
    }
    fn pop(&mut self) -> Option<RawEvent> {
        if self.len == 0 { return None; }
        let e = self.events[self.head]; self.head = (self.head + 1) % CAP; self.len -= 1; Some(e)
    }
}
static CORE: Mutex<Core> = Mutex::new(Core {
    queue: [EMPTY_Q; CAP], head: 0, len: 0, keys: [[0; 8]; DEVICES],
    buttons: [0; DEVICES], sequence: 0, session: 1, owner: 0,
    pending: [EMPTY_Q; 32], pending_len: 0, since: 0, layout: 0,
});
static AUTHORIZED: AtomicI32 = AtomicI32::new(0);
static RAW_INODE: AtomicU32 = AtomicU32::new(0);
static DISPATCH_INODE: AtomicU32 = AtomicU32::new(0);
static CONTROL_INODE: AtomicU32 = AtomicU32::new(0);

impl Core {
    fn snapshot(&self) -> ([u32; 8], u32) {
        let mut keys = [0; 8];
        for device in &self.keys { for i in 0..8 { keys[i] |= device[i]; } }
        (keys, self.buttons.iter().fold(0, |a, b| a | b))
    }
    fn enqueue(&mut self, mut raw: RawEvent) {
        if self.len == CAP {
            // Invalidate every outstanding response; next record carries the
            // complete physical state and releases application-held controls.
            self.session = self.session.wrapping_add(1);
            self.pending_len = 0; self.head = 0; self.len = 0;
            raw.kind = RESET;
        }
        self.sequence = self.sequence.wrapping_add(1);
        raw.version = VERSION; raw.sequence = self.sequence; raw.session = self.session;
        let (keys, buttons) = self.snapshot(); raw.keys = keys; raw.buttons = buttons;
        let i = (self.head + self.len) % CAP;
        self.queue[i] = Queued { raw, focus: crate::drivers::wm::input_epoch() };
        if self.len == 0 && self.pending_len == 0 { self.since = crate::time::uptime_ms(); }
        self.len += 1;
    }
    fn pop(&mut self) -> Option<Queued> {
        if self.len == 0 { return None; }
        let q = self.queue[self.head]; self.head = (self.head + 1) % CAP; self.len -= 1;
        Some(q)
    }
    fn reset(&mut self) {
        self.session = self.session.wrapping_add(1);
        self.pending_len = 0; self.head = 0; self.len = 0;
        self.enqueue(EMPTY);
    }
}

pub fn authorize(pid: i32) { AUTHORIZED.store(pid, Ordering::Release); }
pub fn revoke(pid: i32) {
    without_interrupts(|| {
        let mut c = CORE.lock();
        if c.owner == pid { c.owner = 0; c.reset(); }
        let _ = AUTHORIZED.compare_exchange(pid, 0, Ordering::AcqRel, Ordering::Relaxed);
    });
}

pub fn key(device: usize, code: u32, down: bool) {
    if device >= DEVICES || code == 0 || code >= 256 { return; }
    // Emergency diagnostics must not depend on inputd or the scheduler lock.
    if code == 0x58 {
        if down {
            let _ = crate::fb_panic::try_show(format_args!(
                "{}\n=== F12 DEBUG DUMP ===\n{}\n{}\n{}\n{}\n{}",
                crate::fb_panic::VideoDebugSnapshot, crate::smp::DebugSnapshot,
                crate::drivers::net::DebugSnapshot, crate::drivers::net::e1000e_min::DebugSnapshot,
                crate::syscalls::handler::PollDebugSnapshot, crate::observability::DebugSnapshot,
            ));
        }
        return;
    }
    without_interrupts(|| {
        let mut c = CORE.lock(); let i = code as usize;
        let was = held(&c.keys[device], i);
        if down { c.keys[device][i / 32] |= 1 << (i % 32); }
        else { c.keys[device][i / 32] &= !(1 << (i % 32)); }
        c.enqueue(RawEvent { kind: KEY, device: device as u32, code,
            action: if !down { UP } else if was { REPEAT } else { DOWN }, ..EMPTY });
    });
}
pub fn pointer(device: usize, x: i32, y: i32, wheel: i32, buttons: u32) {
    if device >= DEVICES { return; }
    without_interrupts(|| { let mut c = CORE.lock(); c.buttons[device] = buttons & 31;
        let buttons = c.buttons.iter().fold(0, |a, b| a | b);
        POINTER_QUEUE.lock().push(RawEvent { kind: POINTER, device: device as u32, x, y, wheel, buttons, ..EMPTY }); });
}
pub fn disconnect(device: usize) {
    if device >= DEVICES { return; }
    without_interrupts(|| { let mut c = CORE.lock(); c.keys[device] = [0; 8];
        c.buttons[device] = 0;
        let buttons = c.buttons.iter().fold(0, |a, b| a | b);
        POINTER_QUEUE.lock().push(RawEvent { kind: POINTER, buttons, ..EMPTY }); c.reset(); });
}

pub fn register(devfs: &crate::filesystem::devfs::DevFS) {
    use alloc::boxed::Box;
    use crate::device::char::NullDevice;
    RAW_INODE.store(devfs.register_char("input/events", Box::new(NullDevice)), Ordering::Release);
    DISPATCH_INODE.store(devfs.register_char("input/dispatch", Box::new(NullDevice)), Ordering::Release);
    CONTROL_INODE.store(devfs.register_char("input/control", Box::new(NullDevice)), Ordering::Release);
}
// VFS puts mount ID in the top byte.
pub fn node(inode: u32) -> u32 {
    let inode = inode & 0x00ff_ffff;
    if inode == 0 { return 0; }
    if inode == RAW_INODE.load(Ordering::Acquire) { 1 }
    else if inode == DISPATCH_INODE.load(Ordering::Acquire) { 2 }
    else if inode == CONTROL_INODE.load(Ordering::Acquire) { 3 } else { 0 }
}
pub fn allowed(pid: i32, node: u32) -> bool {
    node == 3 || (pid > 0 && AUTHORIZED.load(Ordering::Acquire) == pid)
}
const EINVAL: usize = (-22isize) as usize;
const EPERM: usize = (-1isize) as usize;
pub const AGAIN: usize = (-11isize) as usize;

pub fn readable(pid: i32, node: u32) -> bool {
    if !allowed(pid, node) { return true; }
    if node == 3 { return true; }
    without_interrupts(|| { let c = CORE.lock(); node == 1 && (c.owner == 0 || (c.pending_len == 0 && c.len != 0)) })
}
pub fn read(pid: i32, node: u32, out: &mut [u8]) -> usize {
    if !allowed(pid, node) { return EPERM; }
    if out.is_empty() { return 0; }
    without_interrupts(|| {
        let mut c = CORE.lock();
        if node == 3 {
            let status = Control { version: VERSION, layout: c.layout, active: u32::from(c.owner != 0), command: 0 };
            return copy_out(&status, out);
        }
        if node != 1 || out.len() < core::mem::size_of::<RawEvent>() { return EINVAL; }
        if c.owner == 0 { c.owner = pid; c.reset(); }
        if c.owner != pid { return EPERM; }
        if c.pending_len != 0 { return AGAIN; }
        let size = core::mem::size_of::<RawEvent>();
        let count = (out.len() / size).min(32).min(c.len);
        if count == 0 { return AGAIN; }
        for i in 0..count {
            let q = c.pop().unwrap();
            c.pending[i] = q;
            copy_out(&q.raw, &mut out[i * size..]);
        }
        c.pending_len = count; c.since = crate::time::uptime_ms();
        count * size
    })
}
fn copy_out<T: Copy>(value: &T, out: &mut [u8]) -> usize {
    let size = core::mem::size_of::<T>(); if out.len() < size { return EINVAL; }
    unsafe { core::ptr::copy_nonoverlapping(value as *const T as *const u8, out.as_mut_ptr(), size); }
    size
}
pub fn write(pid: i32, node: u32, bytes: &[u8]) -> usize {
    if !allowed(pid, node) { return EPERM; }
    if node == 3 {
        if bytes.len() != core::mem::size_of::<Control>() { return EINVAL; }
        let cmd = unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const Control) };
        if cmd.version != VERSION || cmd.layout > 1 { return EINVAL; }
        return without_interrupts(|| {
            let mut c = CORE.lock();
            if cmd.command == 0 && c.owner == pid { c.layout = cmd.layout; return bytes.len(); }
            if !matches!(cmd.command, SET_LAYOUT | NEXT_LAYOUT | RELOAD) { return EINVAL; }
            if c.owner == 0 { return AGAIN; }
            c.enqueue(RawEvent { kind: COMMAND, code: cmd.command, action: cmd.layout, ..EMPTY });
            bytes.len()
        });
    }
    let size = core::mem::size_of::<Dispatch>();
    if node != 2 || bytes.is_empty() || bytes.len() % size != 0 || bytes.len() / size > 32 { return EINVAL; }
    let count = bytes.len() / size;
    let mut replies = [Dispatch::default(); 32];
    for i in 0..count {
        let reply = unsafe { core::ptr::read_unaligned(bytes[i * size..].as_ptr() as *const Dispatch) };
    if reply.version != VERSION || reply.text_len > 32
        || core::str::from_utf8(&reply.text[..reply.text_len as usize]).is_err()
        || reply.modifiers & !15 != 0 || reply.buttons & !31 != 0
        || reply.x.unsigned_abs() > 32767 || reply.y.unsigned_abs() > 32767
        || reply.wheel.unsigned_abs() > 120 { return EINVAL; }
        replies[i] = reply;
    }
    let batch = without_interrupts(|| {
        let mut c = CORE.lock();
        if c.owner != pid || c.pending_len != count { return None; }
        for i in 0..count {
            let q = c.pending[i]; let reply = replies[i];
            if (q.raw.sequence, q.raw.session) != (reply.sequence, reply.session) { return None; }
        }
        let batch = c.pending;
        c.pending_len = 0; c.since = crate::time::uptime_ms(); Some(batch)
    });
    let Some(batch) = batch else { return EINVAL; };
    for i in 0..count { deliver(batch[i], replies[i]); }
    bytes.len()
}

fn deliver(q: Queued, reply: Dispatch) {
    match q.raw.kind {
        POINTER => {
            let before = crate::drivers::wm::input_epoch();
            crate::drivers::mouse::apply_motion(reply.x, reply.y, reply.wheel, reply.buttons as u8);
            let after = crate::drivers::wm::input_epoch();
            // A click in this ordered stream changes the destination of later
            // queued keys. External focus changes never retarget old input.
            if before == q.focus && after != before {
                without_interrupts(|| {
                    let mut c = CORE.lock();
                    for n in 0..c.len { let i = (c.head + n) % CAP;
                        if c.queue[i].focus == before { c.queue[i].focus = after; }
                    }
                });
            }
        },
        RESET => {
            crate::drivers::wm::reset_input();
        }
        KEY => {
            crate::drivers::wm::dispatch_input(q.focus, q.raw.code, q.raw.action, reply.modifiers,
                &reply.text[..reply.text_len as usize]);
            if !crate::drivers::wm::is_ready() && q.raw.action != UP {
                let mut guard = crate::drivers::keyboard_buffer::KEYBOARD_BUFFER.lock();
                if let Some(buf) = guard.as_mut() {
                    if reply.modifiers & CTRL != 0 {
                        if let Some(b) = control_byte(q.raw.code) { buf.push(b); }
                    } else {
                        match q.raw.code { 0x1c => buf.push(b'\n'), 0x0e => buf.push(8),
                            0x0f => buf.push(b'\t'), _ => for b in &reply.text[..reply.text_len as usize] { buf.push(*b); } }
                    }
                }
            }
        }
        _ => {}
    }
}

// BSP timer bottom half, independent of the global scheduler lock.
pub fn pointer_maintenance() {
    for _ in 0..64 {
        let event = without_interrupts(|| POINTER_QUEUE.lock().pop());
        let Some(e) = event else { break; };
        let focus = crate::drivers::wm::input_epoch();
        deliver(Queued { raw: e, focus }, Dispatch { x: e.x, y: e.y, wheel: e.wheel, buttons: e.buttons, ..Dispatch::default() });
    }
}

// Keyboard fallback and watchdog remain under the scheduler lock.
pub fn maintenance() {
    for _ in 0..64 {
        let q = without_interrupts(|| {
            let mut c = CORE.lock();
            if c.owner != 0 && (c.pending_len != 0 || c.len != 0)
                && crate::time::uptime_ms().saturating_sub(c.since) > 1000 {
                c.owner = 0; c.reset();
            }
            if c.owner != 0 { None } else { c.pop() }
        });
        let Some(q) = q else { break; };
        let mods = modifiers(&q.raw.keys);
        let mut reply = Dispatch { modifiers: mods, x: q.raw.x, y: q.raw.y,
            wheel: q.raw.wheel, buttons: q.raw.buttons, ..Dispatch::default() };
        if q.raw.kind == KEY && q.raw.action != UP && mods & (CTRL | ALT) == 0 {
            let ch = us(q.raw.code, mods & SHIFT != 0);
            if ch != '\0' { reply.text_len = ch.encode_utf8(&mut reply.text).len() as u32; }
        }
        deliver(q, reply);
    }
}
