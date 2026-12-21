//! PS/2 set-1 decoder. Interpretation and routing live outside IRQ1.
use crate::drivers::pic::PICS;
use core::sync::atomic::{AtomicU8, Ordering};
pub const KEYBOARD_INT: u8 = 33;
static PREFIX: AtomicU8 = AtomicU8::new(0);
static PAUSE: AtomicU8 = AtomicU8::new(0);
#[unsafe(naked)]
pub extern "C" fn keyboard() {
    unsafe {
        core::arch::naked_asm!(
            "cli",
            // Save every GPR before using AX as a segment-selector scratch.
            // PUSHAD layout at this point:
            //   +0 edi, +4 esi, +8 ebp, +12 saved_esp,
            //   +16 ebx, +20 edx, +24 ecx, +28 eax,
            //   +32 eip, +36 cs, +40 eflags, [+44 user_esp, +48 user_ss]
            "pusha",
            "cld",
            "mov ax, 0x10",
            "mov ds, ax",
            "mov es, ax",
            "call keyboard_handler",
            // Restore the proper data selectors BEFORE popa.  AX is safe to
            // use here because the interrupted EAX is still saved at [esp+28].
            // The old code did this after popa with CX and therefore corrupted
            // userspace ECX on every key press.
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
pub extern "C" fn keyboard_handler() {
    let byte = crate::io::inb(0x60);
    let pause = PAUSE.load(Ordering::Relaxed);
    if pause != 0 {
        PAUSE.store(pause - 1, Ordering::Relaxed);
        if pause == 1 { super::input::key(0, 0xff, true); super::input::key(0, 0xff, false); }
    } else if byte == 0xe1 { PAUSE.store(5, Ordering::Relaxed); }
    else if byte == 0xe0 { PREFIX.store(0x80, Ordering::Relaxed); }
    else {
        let prefix = PREFIX.swap(0, Ordering::Relaxed);
        let base = byte & 0x7f;
        // PrintScreen's fake Shift is not a physical modifier.
        if !(prefix != 0 && (base == 0x2a || base == 0x36)) {
            super::input::key(0, (base | prefix) as u32, byte & 0x80 == 0);
        }
    }
    PICS.end_interrupt(KEYBOARD_INT);
}
