mod policy;

use std::{fs::OpenOptions, io::{self, Read, Write}};
use popugos_input::*;

fn main() -> io::Result<()> {
    let mut policy = policy::Policy::load("/etc/input.conf")?;
    if policy.remember {
        if let Ok(saved) = std::fs::read_to_string("/var/lib/inputd/layout") {
            policy.layout = u32::from(saved.trim() == "ru");
        }
    }
    let mut raw = OpenOptions::new().read(true).open("/dev/input/events")?;
    let mut dispatch = OpenOptions::new().write(true).open("/dev/input/dispatch")?;
    println!("inputd: keyboard and pointer service ready, layout={}", policy.name());
    let mut published = None;
    loop {
        let mut events = [RawEvent::default(); 32];
        let bytes = unsafe { std::slice::from_raw_parts_mut(events.as_mut_ptr() as *mut u8, size_of::<RawEvent>() * 32) };
        let n = raw.read(bytes)?;
        if n == 0 || n % size_of::<RawEvent>() != 0 { return Err(io::Error::other("invalid input batch")); }
        let count = n / size_of::<RawEvent>();
        let mut replies = [Dispatch::default(); 32];
        let mut reset = false;
        for (i, event) in events[..count].iter().copied().enumerate() {
        reset |= event.kind == RESET;
        if event.version != VERSION { return Err(io::Error::other("input ABI mismatch")); }
        if event.kind == COMMAND && event.code == RELOAD {
            match policy::Policy::load("/etc/input.conf") {
                Ok(mut new) => { new.layout = policy.layout; policy = new; println!("inputd: configuration reloaded"); }
                Err(error) => eprintln!("inputd: reload rejected: {error}"),
            }
        }
        replies[i] = policy.apply(event);
        }
        let bytes = unsafe { std::slice::from_raw_parts(replies.as_ptr() as *const u8, size_of::<Dispatch>() * count) };
        // A reset/overflow/watchdog can invalidate an in-flight reply. The next
        // read reattaches and receives the authoritative physical snapshot.
        if let Err(error) = dispatch.write_all(bytes) {
            if error.raw_os_error() != Some(22) { return Err(error); }
            continue;
        }
        if published != Some(policy.layout) || reset {
            popugos::input::command(0, policy.layout)?;
            published = Some(policy.layout);
            if policy.remember {
                if let Err(error) = save_layout(policy.name()) { eprintln!("inputd: cannot save layout: {error}"); }
            }
        }
    }
}

fn save_layout(name: &str) -> io::Result<()> {
    std::fs::create_dir_all("/var/lib/inputd")?;
    std::fs::write("/var/lib/inputd/layout.new", name)?;
    std::fs::rename("/var/lib/inputd/layout.new", "/var/lib/inputd/layout")
}
