use popugos_input::*;
use std::{fs, io};

pub struct Policy {
    maps: [[[char; 2]; 256]; 2],
    pub layout: u32,
    pub remember: bool,
    caps: bool,
    toggle_held: bool,
    speed: i32,
    natural: bool,
    left: bool,
    remainder: [i32; 2],
}

fn invalid(message: &str) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, message) }
impl Policy {
    pub fn load(path: &str) -> io::Result<Self> {
        let mut p = Self { maps: [[[ '\0'; 2]; 256]; 2], layout: 0, remember: true,
            caps: false, toggle_held: false, speed: 100, natural: false, left: false, remainder: [0; 2] };
        for line in fs::read_to_string(path)?.lines() {
            let line = line.trim(); if line.is_empty() || line.starts_with('#') { continue; }
            let (key, value) = line.split_once('=').ok_or_else(|| invalid("expected key=value"))?;
            let value = value.trim();
            match key.trim() {
                "layouts" if value == "us,ru" => {},
                "toggle" if value == "Alt+Shift" => {},
                "scope" if value == "global" => {},
                "default" if matches!(value, "us" | "ru") => p.layout = u32::from(value == "ru"),
                "remember" => p.remember = value.parse().map_err(|_| invalid("invalid remember"))?,
                "mouse_speed" => { p.speed = value.parse().map_err(|_| invalid("invalid mouse_speed"))?;
                    if !(10..=1000).contains(&p.speed) { return Err(invalid("mouse_speed must be 10..1000 percent")); } }
                "natural_scroll" => p.natural = value.parse().map_err(|_| invalid("invalid natural_scroll"))?,
                "left_handed" => p.left = value.parse().map_err(|_| invalid("invalid left_handed"))?,
                _ => return Err(invalid("unsupported input setting")),
            }
        }
        let base = std::path::Path::new(path).parent().unwrap().join("keymaps");
        p.maps[0] = parse_map(&fs::read_to_string(base.join("us.map"))?)?;
        p.maps[1] = parse_map(&fs::read_to_string(base.join("ru.map"))?)?;
        Ok(p)
    }
    pub fn name(&self) -> &'static str { if self.layout == 0 { "us" } else { "ru" } }
    pub fn apply(&mut self, e: RawEvent) -> Dispatch {
        let mut mods = modifiers(&e.keys);
        if e.kind == RESET {
            self.toggle_held = mods & (ALT | SHIFT) == ALT | SHIFT;
            self.remainder = [0; 2];
        }
        if e.kind == COMMAND {
            match e.code { SET_LAYOUT => self.layout = e.action.min(1), NEXT_LAYOUT => self.layout ^= 1, _ => {} }
        }
        if e.kind == KEY {
            if e.code == 0x3a && e.action == DOWN { self.caps = !self.caps; }
            let combo = mods & (ALT | SHIFT) == ALT | SHIFT;
            if combo && !self.toggle_held { self.layout ^= 1; }
            self.toggle_held = combo;
        }
        if self.caps { mods |= CAPS; }
        let mut out = Dispatch { version: VERSION, sequence: e.sequence, session: e.session,
            modifiers: mods, buttons: e.buttons, ..Dispatch::default() };
        if e.kind == KEY && e.action != UP && mods & (CTRL | ALT) == 0 && e.code < 256 {
            let pair = self.maps[self.layout as usize][e.code as usize];
            let shift = (mods & SHIFT != 0) ^ (self.caps && pair[0].is_alphabetic());
            let ch = pair[usize::from(shift)];
            if ch != '\0' { out.text_len = ch.encode_utf8(&mut out.text).len() as u32; }
        }
        if e.kind == POINTER {
            let mut scaled = [0; 2];
            for (i, delta) in [e.x, e.y].into_iter().enumerate() {
                let value = delta.clamp(-32767, 32767) * self.speed + self.remainder[i];
                scaled[i] = (value / 100).clamp(-32767, 32767);
                self.remainder[i] = value % 100;
            }
            out.x = scaled[0]; out.y = scaled[1];
            out.wheel = (if self.natural { -e.wheel } else { e.wheel }).clamp(-120, 120);
            if self.left { out.buttons = (e.buttons & !3) | ((e.buttons & 1) << 1) | ((e.buttons & 2) >> 1); }
        }
        out
    }
}

fn scalar(s: &str) -> io::Result<char> {
    if let Some(hex) = s.strip_prefix("U+") {
        return u32::from_str_radix(hex, 16).ok().and_then(char::from_u32).filter(|c| !c.is_control()).ok_or_else(|| invalid("invalid scalar"));
    }
    let mut chars = s.chars(); let c = chars.next().ok_or_else(|| invalid("empty scalar"))?;
    if chars.next().is_some() || c.is_control() { return Err(invalid("expected one printable scalar")); }
    Ok(c)
}
fn parse_map(text: &str) -> io::Result<[[char; 2]; 256]> {
    let mut map = [['\0'; 2]; 256];
    for line in text.lines() {
        let line = line.trim(); if line.is_empty() || line.starts_with('#') { continue; }
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() != 3 { return Err(invalid("expected key normal shift")); }
        let code = usize::from_str_radix(fields[0], 16).map_err(|_| invalid("invalid key ID"))?;
        if code >= 256 || map[code][0] != '\0' { return Err(invalid("duplicate or invalid key ID")); }
        map[code] = [scalar(fields[1])?, scalar(fields[2])?];
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn policy() -> Policy { Policy::load(concat!(env!("CARGO_MANIFEST_DIR"), "/../../rootfs/etc/input.conf")).unwrap() }
    #[test] fn russian_and_caps() {
        let mut p = policy(); p.layout = 1;
        let e = RawEvent { kind: KEY, code: 0x10, action: DOWN, ..RawEvent::default() };
        let out = p.apply(e); assert_eq!(&out.text[..out.text_len as usize], "й".as_bytes());
        p.apply(RawEvent { code: 0x3a, ..e });
        let out = p.apply(e); assert_eq!(&out.text[..out.text_len as usize], "Й".as_bytes());
    }
    #[test] fn toggle_once_and_control_has_no_text() {
        let mut p = policy(); let mut keys = [0; 8];
        keys[1] = (1 << (0x38 - 32)) | (1 << (0x2a - 32));
        let e = RawEvent { kind: KEY, code: 0x2a, action: DOWN, keys, ..RawEvent::default() };
        p.apply(e); p.apply(RawEvent { action: REPEAT, ..e }); assert_eq!(p.layout, 1);
        keys = [0; 8]; keys[0] = 1 << 0x1d;
        assert_eq!(p.apply(RawEvent { code: 0x2e, keys, ..e }).text_len, 0);
    }
    #[test] fn pointer_fraction_and_swap() {
        let mut p = policy(); p.speed = 50; p.left = true; p.natural = true;
        let e = RawEvent { kind: POINTER, x: 1, wheel: 1, buttons: 1, ..RawEvent::default() };
        let a = p.apply(e); let b = p.apply(e);
        assert_eq!((a.x, b.x, b.buttons, b.wheel), (0, 1, 2, -1));
    }
    #[test] fn rejects_bad_maps() {
        assert!(parse_map("10 U+D800 Q").is_err());
        assert!(parse_map("10 q Q\n10 w W").is_err());
        assert!(parse_map("100 q Q").is_err());
    }
}
