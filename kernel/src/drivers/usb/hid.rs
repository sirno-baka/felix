//! Boot-protocol HID keyboard/mouse with persistent interrupt-IN transfers.
use super::{desc, driver::UsbMatch, ohci::Ohci};
use crate::sync::mutex::Mutex;
use interrupt_sync::without_interrupts;
use popugos_input::usb_key;

pub static DRIVER: super::driver::UsbDriver = super::driver::UsbDriver {
    name: "usbhid",
    matches: &[
        UsbMatch::InterfaceClass { class: desc::CLASS_HID, subclass: Some(desc::HID_BOOT), protocol: Some(desc::HID_BOOT_KEYBOARD) },
        UsbMatch::InterfaceClass { class: desc::CLASS_HID, subclass: Some(desc::HID_BOOT), protocol: Some(desc::HID_BOOT_MOUSE) },
    ], probe, disconnect,
};
#[derive(Clone, Copy)]
struct State { used: bool, mmio: usize, addr: u8, iface: u8, keys: [u8; 8], repeat: u32, due: u64 }
const EMPTY: State = State { used: false, mmio: 0, addr: 0, iface: 0, keys: [0; 8], repeat: 0, due: 0 };
static STATES: Mutex<[State; 30]> = Mutex::new([EMPTY; 30]);

fn probe(hc: &Ohci, addr: u8, _device: &super::device::UsbDevice,
    iface: Option<&desc::Interface>) -> Result<(), &'static str> {
    let iface = iface.ok_or("HID missing interface")?;
    let ep = iface.endpoints.iter().find(|e| e.is_interrupt() && e.dir_in()).ok_or("HID missing interrupt IN")?;
    let mut empty = [];
    hc.control(addr, &desc::setup(0x21, 0x0b, 0, iface.number as u16, 0), &mut empty, false)?;
    // Report only changes; software repeat is independent of USB polling.
    let _ = hc.control(addr, &desc::setup(0x21, 0x0a, 0, iface.number as u16, 0), &mut empty, false);
    let slot = without_interrupts(|| {
        let mut states = STATES.lock();
        let i = states.iter().position(|s| !s.used)?;
        states[i] = State { used: true, mmio: hc.mmio, addr, iface: iface.number, ..EMPTY };
        Some(i)
    }).ok_or("too many input devices")?;
    if let Err(error) = hc.input_endpoint(addr, iface.number, ep.addr & 15, ep.max_packet, slot + 2, iface.protocol) {
        without_interrupts(|| STATES.lock()[slot] = EMPTY);
        return Err(error);
    }
    crate::println!("[usb-hid] input={} addr={} protocol={}", slot + 2, addr, iface.protocol);
    Ok(())
}

fn disconnect(hc: &Ohci, addr: u8, iface: u8) {
    hc.remove_input_endpoint(addr, iface);
    without_interrupts(|| {
        let mut states = STATES.lock();
        for (i, state) in states.iter_mut().enumerate() {
            if state.used && state.mmio == hc.mmio && state.addr == addr && state.iface == iface {
                crate::drivers::input::disconnect(i + 2); *state = EMPTY;
            }
        }
    });
}

pub fn reset(device: usize) {
    if !(2..32).contains(&device) { return; }
    without_interrupts(|| { let mut states = STATES.lock(); let s = &mut states[device - 2];
        s.keys = [0; 8]; s.repeat = 0; crate::drivers::input::disconnect(device); });
}
pub fn report(device: usize, protocol: u8, bytes: &[u8]) {
    if !(2..32).contains(&device) { return; }
    if protocol == desc::HID_BOOT_MOUSE {
        if bytes.len() >= 3 {
            crate::drivers::input::pointer(device, bytes[1] as i8 as i32, bytes[2] as i8 as i32, 0, (bytes[0] & 7) as u32);
        }
        return;
    }
    if bytes.len() != 8 { return; }
    // ErrorRollOver/POSTFail/ErrorUndefined are not releases. Preserve the last
    // known state until a valid report can reconcile all physical keys.
    if bytes[2..].iter().any(|b| (1..=3).contains(b)) { return; }
    without_interrupts(|| {
        let mut states = STATES.lock(); let state = &mut states[device - 2];
        if !state.used { return; }
        for bit in 0..8 {
            if (state.keys[0] ^ bytes[0]) & (1 << bit) != 0 {
                crate::drivers::input::key(device, usb_key(224 + bit), bytes[0] & (1 << bit) != 0);
            }
        }
        for usage in state.keys[2..].iter().copied().filter(|u| *u > 3) {
            if !bytes[2..].contains(&usage) {
                let code = usb_key(usage); crate::drivers::input::key(device, code, false);
                if state.repeat == code { state.repeat = 0; }
            }
        }
        for usage in bytes[2..].iter().copied().filter(|u| *u > 3) {
            if !state.keys[2..].contains(&usage) {
                let code = usb_key(usage); crate::drivers::input::key(device, code, true);
                if code != 0 && code != 0x3a { state.repeat = code; state.due = crate::time::uptime_ms() + 500; }
            }
        }
        state.keys.copy_from_slice(bytes);
    });
}
pub fn repeat_tick() {
    without_interrupts(|| {
        let mut states = STATES.lock(); let now = crate::time::uptime_ms();
        for (i, state) in states.iter_mut().enumerate() {
            if state.used && state.repeat != 0 && now >= state.due {
                crate::drivers::input::key(i + 2, state.repeat, true); state.due = now + 33;
            }
        }
    });
}
