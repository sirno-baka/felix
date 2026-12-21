//! Input service control. Ordinary clients cannot read physical input or inject
//! global events; this channel only exposes layout selection and status.
pub use popugos_input::{Control, VERSION, SET_LAYOUT, NEXT_LAYOUT, RELOAD};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};

pub fn status() -> io::Result<Control> {
    let mut file = OpenOptions::new().read(true).open("/dev/input/control")?;
    let mut value = Control::default();
    file.read_exact(bytes_mut(&mut value))?;
    if value.version != VERSION { return Err(io::Error::other("unsupported input protocol")); }
    Ok(value)
}
pub fn command(command: u32, layout: u32) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).open("/dev/input/control")?;
    let value = Control { version: VERSION, command, layout, active: 0 };
    file.write_all(bytes(&value))
}
fn bytes(value: &Control) -> &[u8] {
    unsafe { std::slice::from_raw_parts(value as *const Control as *const u8, size_of::<Control>()) }
}
fn bytes_mut(value: &mut Control) -> &mut [u8] {
    unsafe { std::slice::from_raw_parts_mut(value as *mut Control as *mut u8, size_of::<Control>()) }
}
