//! PS/2 mouse driver (IRQ12) + software cursor.
//!
//! Protocol: standard 3-byte packets. The IRQ path only updates state/events;
//! the WM compositor owns all cursor drawing as its final overlay layer.

use crate::drivers::framebuffer::FRAMEBUFFER;
use crate::drivers::pic::PICS;
use crate::io::{inb, io_wait, outb};
use crate::time::jiffies;
use crate::{debugln, println};
use core::arch::naked_asm;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

/// IRQ12 remapped: 32 + 12 = 44
pub const MOUSE_INT: u8 = 44;

const PS2_DATA: u16 = 0x60;
const PS2_STATUS: u16 = 0x64;
const PS2_CMD: u16 = 0x64;

const STATUS_OUTPUT: u8 = 1 << 0;
const STATUS_INPUT: u8 = 1 << 1;
const STATUS_AUX: u8 = 1 << 5;

static READY: AtomicBool = AtomicBool::new(false);
static CYCLE: AtomicU8 = AtomicU8::new(0);
static PACKET_LEN: AtomicU8 = AtomicU8::new(3);
static PACKET: [AtomicU8; 4] = [
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
];

/// Absolute cursor position (screen pixels).
static TIME: AtomicU32 = AtomicU32::new(0);
static POS_X: AtomicU32 = AtomicU32::new(400);
static POS_Y: AtomicU32 = AtomicU32::new(300);
/// Bit0=left, bit1=right, bit2=middle
static BUTTONS: AtomicU8 = AtomicU8::new(0);
static PREV_BUTTONS: AtomicU8 = AtomicU8::new(0);

/// Software cursor dimensions. Pixel storage lives nowhere: the cursor is
/// rendered directly as the compositor's top-most layer.
pub const CUR_W: usize = 12;
pub const CUR_H: usize = 20;

/// Simple arrow bitmap (1 = foreground).
const CURSOR_MASK: [[u8; CUR_W]; CUR_H] = [
    [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0],
    [1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0],
    [1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0],
    [1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0],
    [1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0],
    [1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0],
    [1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0],
    [1, 1, 0, 0, 1, 1, 1, 1, 0, 0, 0, 0],
    [1, 0, 0, 0, 0, 1, 1, 1, 0, 0, 0, 0],
    [0, 0, 0, 0, 0, 1, 1, 1, 1, 0, 0, 0],
    [0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 0, 0],
    [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
];

pub fn is_ready() -> bool {
    READY.load(Ordering::Relaxed)
}

pub fn position() -> (i32, i32) {
    (
        POS_X.load(Ordering::Relaxed) as i32,
        POS_Y.load(Ordering::Relaxed) as i32,
    )
}

pub fn buttons() -> u8 {
    BUTTONS.load(Ordering::Relaxed)
}

/// Snapshot for userspace / WM.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct MouseState {
    pub x: i32,
    pub y: i32,
    pub buttons: u8,
    pub _pad: [u8; 3],
}

pub fn state() -> MouseState {
    MouseState {
        x: POS_X.load(Ordering::Relaxed) as i32,
        y: POS_Y.load(Ordering::Relaxed) as i32,
        buttons: BUTTONS.load(Ordering::Relaxed),
        _pad: [0; 3],
    }
}

fn wait_input_clear() {
    for _ in 0..100_000 {
        if inb(PS2_STATUS) & STATUS_INPUT == 0 {
            return;
        }
        io_wait();
    }
}

fn wait_output_full() -> bool {
    for _ in 0..100_000 {
        if inb(PS2_STATUS) & STATUS_OUTPUT != 0 {
            return true;
        }
        io_wait();
    }
    false
}

fn mouse_write(val: u8) {
    wait_input_clear();
    outb(PS2_CMD, 0xD4); // next byte → mouse
    wait_input_clear();
    outb(PS2_DATA, val);
}

fn mouse_read() -> u8 {
    if wait_output_full() { inb(PS2_DATA) } else { 0 }
}

fn set_sample_rate(rate: u8) -> bool {
    mouse_write(0xF3);
    if mouse_read() != 0xFA {
        return false;
    }
    mouse_write(rate);
    mouse_read() == 0xFA
}

/// Initialize 8042 aux device + enable streaming. Call with IF=0 after PIC init.
pub fn init() {
    debugln!("[mouse] init");

    // Enable auxiliary device
    wait_input_clear();
    outb(PS2_CMD, 0xA8);
    io_wait();

    // Read controller command byte
    wait_input_clear();
    outb(PS2_CMD, 0x20);
    let mut cmd = if wait_output_full() {
        inb(PS2_DATA)
    } else {
        0x47
    };
    cmd |= 0x02; // enable IRQ12
    cmd |= 0x01; // keep IRQ1 (keyboard) enabled — writing the command byte
    // without this bit kills the kbd on many laptops.
    cmd &= !0x20; // enable mouse clock (clear disable bit)
    cmd &= !0x10; // enable keyboard clock

    wait_input_clear();
    outb(PS2_CMD, 0x60);
    wait_input_clear();
    outb(PS2_DATA, cmd);

    // Reset mouse
    mouse_write(0xFF);
    let ack = mouse_read();
    if ack != 0xFA {
        debugln!("[mouse] reset no ACK ({:#x}), trying anyway", ack);
    }
    let _aa = mouse_read(); // 0xAA self-test
    let _id = mouse_read(); // initial device id

    // Defaults
    mouse_write(0xF6);
    let _ = mouse_read();

    // IntelliMouse negotiation. A wheel-capable device changes its id to 3
    // after the 200/100/80 sample-rate sequence (Explorer mice may report 4).
    let wheel_id = if set_sample_rate(200) && set_sample_rate(100) && set_sample_rate(80) {
        mouse_write(0xF2);
        if mouse_read() == 0xFA {
            mouse_read()
        } else {
            0
        }
    } else {
        0
    };
    PACKET_LEN.store(
        if wheel_id == 3 || wheel_id == 4 { 4 } else { 3 },
        Ordering::Relaxed,
    );

    // Enable data reporting
    mouse_write(0xF4);
    let ack2 = mouse_read();
    if ack2 != 0xFA {
        debugln!("[mouse] enable stream no ACK ({:#x})", ack2);
    }

    // Center cursor on screen if FB known
    if let Some(fb) = FRAMEBUFFER.lock().as_ref() {
        POS_X.store((fb.info.width as u32) / 2, Ordering::Relaxed);
        POS_Y.store((fb.info.height as u32) / 2, Ordering::Relaxed);
    }

    CYCLE.store(0, Ordering::Relaxed);
    READY.store(true, Ordering::SeqCst);
    debugln!("[mouse] ready");
}

#[unsafe(naked)]
pub extern "C" fn mouse_irq() {
    unsafe {
        naked_asm!(
            "cli",
            "pusha",
            "cld",
            "mov ax, 0x10",
            "mov ds, ax",
            "mov es, ax",
            "call mouse_handler",
            // Inspect the interrupted CS while all GPRs are still saved.
            // Never use CX after popa: that corrupts the interrupted context.
            "mov ax, [esp + 36]",
            "and ax, 3",
            "cmp ax, 3",
            "jne 1f",
            "mov ax, 0x23",
            "jmp 2f",
            "1:",
            "mov ax, 0x10",
            "2:",
            "mov ds, ax",
            "mov es, ax",
            "popa",
            "iretd",
        );
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn mouse_handler() {
    // Only consume AUX data
    let status = inb(PS2_STATUS);
    if status & STATUS_OUTPUT == 0 {
        PICS.end_interrupt(MOUSE_INT);
        return;
    }
    // If not AUX, leave byte for keyboard (shouldn't happen on IRQ12)
    if status & STATUS_AUX == 0 {
        PICS.end_interrupt(MOUSE_INT);
        return;
    }

    let byte = inb(PS2_DATA);
    let cycle = CYCLE.load(Ordering::Relaxed);

    // Byte 0 must have bit 3 set (always 1 in valid packets)
    if cycle == 0 && (byte & 0x08) == 0 {
        PICS.end_interrupt(MOUSE_INT);
        return;
    }

    PACKET[cycle as usize].store(byte, Ordering::Relaxed);
    let next = cycle + 1;
    if next >= PACKET_LEN.load(Ordering::Relaxed) {
        CYCLE.store(0, Ordering::Relaxed);
        process_packet();
    } else {
        CYCLE.store(next, Ordering::Relaxed);
    }

    PICS.end_interrupt(MOUSE_INT);
}

fn process_packet() {
    let b0 = PACKET[0].load(Ordering::Relaxed);
    let b1 = PACKET[1].load(Ordering::Relaxed);
    let b2 = PACKET[2].load(Ordering::Relaxed);
    let b3 = PACKET[3].load(Ordering::Relaxed);

    // Overflow → ignore move
    if b0 & 0xC0 != 0 {
        return;
    }

    let mut dx = b1 as i32;
    let mut dy = b2 as i32;
    if b0 & 0x10 != 0 {
        dx |= !0xFF; // sign extend X
    }
    if b0 & 0x20 != 0 {
        dy |= !0xFF; // sign extend Y
    }
    // PS/2 Y is opposite to screen Y
    dy = -dy;

    let buttons = b0 & 0x07;
    let nibble = (b3 & 0x0f) as i8;
    let wheel = if PACKET_LEN.load(Ordering::Relaxed) == 4 {
        (if nibble & 8 != 0 { nibble | !0x0f } else { nibble }) as i32
    } else { 0 };
    super::input::pointer(1, dx, dy, wheel, buttons as u32);
}

/// Apply interpreted motion in the input bottom half, never in IRQ12.
pub fn apply_motion(dx: i32, dy: i32, wheel: i32, buttons: u8) {
    let prev = BUTTONS.swap(buttons, Ordering::Relaxed);
    PREV_BUTTONS.store(prev, Ordering::Relaxed);

    let (sw, sh) = screen_size();
    let mut x = POS_X.load(Ordering::Relaxed) as i32 + dx;
    let mut y = POS_Y.load(Ordering::Relaxed) as i32 + dy;
    if x < 0 {
        x = 0;
    }
    if y < 0 {
        y = 0;
    }
    if x >= sw {
        x = sw - 1;
    }
    if y >= sh {
        y = sh - 1;
    }
    POS_X.store(x as u32, Ordering::Relaxed);
    POS_Y.store(y as u32, Ordering::Relaxed);

    // Left button edges + drag move → WM only after the compositor is live.
    // This also keeps the raw PS/2 path safe when WM is intentionally disabled
    // for real-hardware diagnostics.
    if crate::drivers::wm::is_ready() {
        if (buttons & 1) != 0 && (prev & 1) == 0 {
            crate::drivers::wm::on_mouse_down(x, y);
        } else if (buttons & 1) == 0 && (prev & 1) != 0 {
            crate::drivers::wm::on_mouse_up(x, y);
        }
        for bit in 1..5 {
            let mask = 1 << bit;
            if (buttons ^ prev) & mask != 0 {
                crate::drivers::wm::on_mouse_button(x, y, bit + 1, buttons & mask != 0);
            }
        }
        if dx != 0 || dy != 0 {
            crate::drivers::wm::on_mouse_move(x, y);
        }
        if wheel != 0 { crate::drivers::wm::on_mouse_wheel(x, y, wheel); }

        // Cursor pixels are owned by the WM compositor. IRQ12 never writes
        // directly to the framebuffer; on_mouse_move() invalidates old/new
        // cursor rectangles through the pending-input path.
    }
}

fn screen_size() -> (i32, i32) {
    if let Some(guard) = FRAMEBUFFER.try_lock() {
        if let Some(fb) = guard.as_ref() {
            return (fb.info.width as i32, fb.info.height as i32);
        }
    }
    (800, 600)
}

/// Draw the cursor at x,y, clipped to a compositor dirty rectangle.
///
/// This never saves/restores pixels. The scene underneath is reconstructed by
/// the compositor before this final top-most layer is painted.
pub fn draw_cursor_clipped(
    fb: &mut crate::drivers::framebuffer::Framebuffer,
    x: i32,
    y: i32,
    clip_x: i32,
    clip_y: i32,
    clip_w: u32,
    clip_h: u32,
) {
    let clip_right = clip_x.saturating_add(clip_w as i32);
    let clip_bottom = clip_y.saturating_add(clip_h as i32);

    for row in 0..CUR_H {
        for col in 0..CUR_W {
            if CURSOR_MASK[row][col] == 0 {
                continue;
            }

            let px = x + col as i32;
            let py = y + row as i32;
            if px < clip_x
                || py < clip_y
                || px >= clip_right
                || py >= clip_bottom
                || px < 0
                || py < 0
                || (px as u32) >= fb.info.width as u32
                || (py as u32) >= fb.info.height as u32
            {
                continue;
            }

            let edge = row == 0
                || col == 0
                || CURSOR_MASK[row.saturating_sub(1)][col] == 0
                || (col + 1 < CUR_W && CURSOR_MASK[row][col + 1] == 0);
            let color = if edge { 0x00_00_00 } else { 0x00_F0_F0_F0 };
            fb.put_pixel_raw(px as u32, py as u32, color);
        }
    }
}
