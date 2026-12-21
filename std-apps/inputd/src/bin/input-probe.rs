//! QEMU integration witness: log actual delivered events and permission checks.
use std::{fs::OpenOptions, thread, time::Duration};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    for path in ["/dev/input/events", "/dev/input/dispatch"] {
        match OpenOptions::new().read(true).write(true).open(path) {
            Err(e) if e.raw_os_error() == Some(1) => println!("[input-probe] denied {path}"),
            other => return Err(format!("unexpected raw-input access: {other:?}").into()),
        }
    }
    let mut window = popugos::Window::builder().title("Input probe").position(40, 40).size(600, 400).build()?;
    println!("[input-probe] ready id={}", window.id());
    loop {
        while let Some(event) = window.poll_event() {
            println!("[input-probe] {event:?}");
            if matches!(event, popugos::WindowEvent::Close) { return Ok(()); }
        }
        thread::sleep(Duration::from_millis(5));
    }
}
