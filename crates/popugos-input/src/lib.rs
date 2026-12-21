#![no_std]

pub use popugos_abi::input::*;

pub fn held(keys: &[u32; 8], code: usize) -> bool {
    code < 256 && keys[code / 32] & (1 << (code % 32)) != 0
}

pub fn modifiers(keys: &[u32; 8]) -> u32 {
    u32::from(held(keys, 0x2a) || held(keys, 0x36)) * SHIFT
        | u32::from(held(keys, 0x1d) || held(keys, 0x9d)) * CTRL
        | u32::from(held(keys, 0x38) || held(keys, 0xb8)) * ALT
}

pub fn us(code: u32, shift: bool) -> char {
    let rows = [
        (0x02, "1234567890-=", "!@#$%^&*()_+"),
        (0x10, "qwertyuiop[]", "QWERTYUIOP{}"),
        (0x1e, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
        (0x2b, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
    ];
    if code == 0x39 { return ' '; }
    for (start, normal, shifted) in rows {
        if code >= start {
            if let Some(ch) = (if shift { shifted } else { normal }).chars().nth((code - start) as usize) {
                return ch;
            }
        }
    }
    '\0'
}

pub fn usb_key(usage: u8) -> u32 {
    const LETTERS: [u8; 26] = [0x1e,0x30,0x2e,0x20,0x12,0x21,0x22,0x23,0x17,0x24,0x25,0x26,0x32,0x31,0x18,0x19,0x10,0x13,0x1f,0x14,0x16,0x2f,0x11,0x2d,0x15,0x2c];
    match usage {
        4..=29 => LETTERS[(usage - 4) as usize] as u32,
        30..=38 => (usage - 28) as u32, 39 => 0x0b,
        40 => 0x1c, 41 => 1, 42 => 0x0e, 43 => 0x0f, 44 => 0x39,
        45 => 0x0c, 46 => 0x0d, 47 => 0x1a, 48 => 0x1b, 49 | 50 => 0x2b,
        51 => 0x27, 52 => 0x28, 53 => 0x29, 54 => 0x33, 55 => 0x34, 56 => 0x35,
        57 => 0x3a, 58..=67 => (usage - 58 + 0x3b) as u32,
        68 => 0x57, 69 => 0x58, 70 => 0xb7, 71 => 0x46, 72 => 0xff,
        73 => 0xd2, 74 => 0xc7, 75 => 0xc9, 76 => 0xd3, 77 => 0xcf, 78 => 0xd1,
        79 => 0xcd, 80 => 0xcb, 81 => 0xd0, 82 => 0xc8,
        83 => 0x45, 84 => 0xb5, 85 => 0x37, 86 => 0x4a, 87 => 0x4e, 88 => 0x9c,
        89 => 0x4f, 90 => 0x50, 91 => 0x51, 92 => 0x4b, 93 => 0x4c, 94 => 0x4d,
        95 => 0x47, 96 => 0x48, 97 => 0x49, 98 => 0x52, 99 => 0x53,
        224 => 0x1d, 225 => 0x2a, 226 => 0x38, 227 => 0xdb,
        228 => 0x9d, 229 => 0x36, 230 => 0xb8, 231 => 0xdc,
        _ => 0,
    }
}

// Terminal control sequences depend on physical keys, never the active layout.
pub fn control_byte(code: u32) -> Option<u8> {
    let c = us(code & 0x7f, false);
    if c.is_ascii_lowercase() { Some(c as u8 - b'a' + 1) }
    else { match code { 0x1a => Some(27), 0x2b => Some(28), 0x1b => Some(29), _ => None } }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn positions() {
        assert_eq!(us(0x10, false), 'q');
        assert_eq!(us(0x29, true), '~');
        assert_eq!(usb_key(4), 0x1e);
        assert_eq!(usb_key(82), 0xc8);
        assert_eq!(control_byte(0x2e), Some(3));
    }
    #[test] fn both_shifts() {
        let mut keys = [0; 8];
        keys[0x36 / 32] |= 1 << (0x36 % 32);
        assert_eq!(modifiers(&keys), SHIFT);
    }
}
