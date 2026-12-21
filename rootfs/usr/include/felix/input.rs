// Input protocol v1. All integer fields are little endian on PopugOS/i386.
// Whole records only; no pointers, implicit padding, or platform-sized fields.
pub const VERSION: u32 = 1;
pub const KEY: u32 = 1;
pub const POINTER: u32 = 2;
pub const RESET: u32 = 3;
pub const COMMAND: u32 = 4;
pub const UP: u32 = 0;
pub const DOWN: u32 = 1;
pub const REPEAT: u32 = 2;
pub const SHIFT: u32 = 1;
pub const CTRL: u32 = 2;
pub const ALT: u32 = 4;
pub const CAPS: u32 = 8;
pub const SET_LAYOUT: u32 = 1;
pub const NEXT_LAYOUT: u32 = 2;
pub const RELOAD: u32 = 3;

// Physical key IDs use the legacy set-1 positions (not raw scancode bytes).
// E0 positions have bit 7 set. USB usages are mapped to these same IDs.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RawEvent {
    pub version: u32,
    pub sequence: u32,
    pub session: u32,
    pub kind: u32,
    pub device: u32,
    pub code: u32,
    pub action: u32,
    pub x: i32,
    pub y: i32,
    pub wheel: i32,
    pub buttons: u32,
    // Aggregate physical state after this event; repairs lost releases and
    // permits simultaneous modifiers held on different keyboards.
    pub keys: [u32; 8],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Dispatch {
    pub version: u32,
    pub sequence: u32,
    pub session: u32,
    pub modifiers: u32,
    pub x: i32,
    pub y: i32,
    pub wheel: i32,
    pub buttons: u32,
    pub text_len: u32,
    pub text: [u8; 32],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Control {
    pub version: u32,
    pub command: u32,
    pub layout: u32,
    pub active: u32,
}

const _: () = assert!(core::mem::size_of::<RawEvent>() == 76);
const _: () = assert!(core::mem::size_of::<Dispatch>() == 68);
const _: () = assert!(core::mem::size_of::<Control>() == 16);
