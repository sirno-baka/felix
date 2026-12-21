#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use libfelix::prelude::*;

#[derive(Clone, Copy, Default)]
struct CpuTimes {
    user: u32,
    system: u32,
    idle: u32,
}

#[derive(Clone, Copy, Default)]
struct MemInfo {
    total_kib: u64,
    managed_kib: u64,
    free_kib: u64,
    used_kib: u64,
}

struct ProcessRow {
    pid: i32,
    ppid: i32,
    cpu: i32,
    state: char,
    name: String,
    ticks: u32,
}

fn read_cpu_snapshot() -> Result<Vec<CpuTimes>, ()> {
    let text = fs::read_to_string("/proc/stat").map_err(|_| ())?;
    let mut cpus = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(name) = fields.next() else { continue };
        if name == "cpu" || !name.starts_with("cpu") {
            continue;
        }
        let values: Vec<u32> = fields.filter_map(|field| field.parse().ok()).collect();
        if values.len() < 4 {
            continue;
        }
        cpus.push(CpuTimes {
            user: values[0],
            system: values[2],
            idle: values[3],
        });
    }
    if cpus.is_empty() { Err(()) } else { Ok(cpus) }
}

fn delta_usage(before: CpuTimes, after: CpuTimes) -> u32 {
    let user = after.user.wrapping_sub(before.user);
    let system = after.system.wrapping_sub(before.system);
    let idle = after.idle.wrapping_sub(before.idle);
    let total = user.saturating_add(system).saturating_add(idle);
    if total == 0 {
        0
    } else {
        user.saturating_add(system).saturating_mul(1000) / total
    }
}

fn read_meminfo() -> MemInfo {
    let Ok(text) = fs::read_to_string("/proc/meminfo") else {
        return MemInfo::default();
    };
    let mut info = MemInfo::default();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        let Some(value) = parts.next().and_then(|v| v.parse::<u64>().ok()) else { continue };
        match key.trim_end_matches(':') {
            "MemTotal" => info.total_kib = value,
            "MemManaged" => info.managed_kib = value,
            "MemFree" => info.free_kib = value,
            "MemUsed" => info.used_kib = value,
            _ => {}
        }
    }
    info
}

fn status_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name == key { Some(value.trim()) } else { None }
    })
}

fn read_processes() -> Vec<ProcessRow> {
    let mut rows = Vec::new();
    let Ok(entries) = fs::read_dir_entries("/proc") else {
        return rows;
    };
    for entry in entries {
        let Ok(pid) = entry.name.parse::<i32>() else { continue };
        let path = format!("/proc/{}/status", pid);
        let Ok(status) = fs::read_to_string(&path) else { continue };
        let name = status_value(&status, "Name").unwrap_or("?").to_string();
        let ppid = status_value(&status, "PPid")
            .and_then(|v| v.parse::<i32>().ok())
            .unwrap_or(-1);
        let cpu = status_value(&status, "Cpu")
            .and_then(|v| v.parse::<i32>().ok())
            .unwrap_or(-1);
        let state = status_value(&status, "State")
            .and_then(|v| v.chars().next())
            .unwrap_or('?');
        let ticks = status_value(&status, "UserTicks").and_then(|v| v.parse::<u32>().ok()).unwrap_or(0).wrapping_add(status_value(&status, "SystemTicks").and_then(|v| v.parse::<u32>().ok()).unwrap_or(0));
        rows.push(ProcessRow { pid, ppid, cpu, state, name, ticks });
    }
    rows.sort_by_key(|row| row.pid);
    rows
}

fn bar(value_tenths: u32, width: usize) -> String {
    let filled = ((value_tenths.min(1000) as usize * width) / 1000).min(width);
    let mut out = String::with_capacity(width + 2);
    out.push('[');
    for i in 0..width {
        out.push(if i < filled { '#' } else { '-' });
    }
    out.push(']');
    out
}

fn mib(kib: u64) -> u64 {
    kib / 1024
}

fn read_profile() -> Vec<(usize, [u32; 9])> {
    let mut rows = Vec::new();
    if let Ok(text) = fs::read_to_string("/proc/stat") {
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            let Some(cpu) = fields.next().and_then(|v| v.strip_prefix("profile")).and_then(|v| v.parse::<usize>().ok()) else { continue };
            let mut values = [0u32; 9];
            for v in &mut values { *v = fields.next().and_then(|x| x.parse().ok()).unwrap_or(0); }
            rows.push((cpu, values));
        }
    }
    rows
}
fn show_profile(old: &mut Vec<(usize, [u32; 9])>) {
    let current = read_profile();
    println!("Kernel profile (million TSC cycles/interval, inclusive):");
    println!("CPU TIMER SCHED LOCK SYSCALL INPUT WM CURSOR HOTPLUG AP");
    for (cpu, values) in &current {
        if let Some((_, prev)) = old.iter().find(|(id, _)| id == cpu) {
            print!("{:>3}", cpu);
            for i in 0..9 { print!(" {:>5}", values[i].wrapping_sub(prev[i]) as u64 * 256 / 1_000_000); }
            println!("");
        }
    }
    *old = current;
}

fn read_syscalls() -> Vec<(u32, u32, u32, u32)> {
    let mut rows = Vec::new();
    if let Ok(text) = fs::read_to_string("/proc/stat") {
        for line in text.lines() {
            let mut f = line.split_whitespace();
            if f.next() != Some("syscall") { continue; }
            let mut v = [0u32; 4];
            for x in &mut v { *x = f.next().and_then(|s| s.parse().ok()).unwrap_or(0); }
            rows.push((v[0], v[1], v[2], v[3]));
        }
    }
    rows
}
fn show_syscalls(old: &mut Vec<(u32, u32, u32, u32)>) {
    let current = read_syscalls();
    let mut delta = Vec::new();
    for &(n, count, time, max) in &current {
        let (_, pc, pt, _) = old.iter().find(|r| r.0 == n).copied().unwrap_or((n,0,0,0));
        let calls = count.wrapping_sub(pc);
        if calls != 0 { delta.push((n, calls, time.wrapping_sub(pt), max)); }
    }
    delta.sort_unstable_by(|a,b| b.2.cmp(&a.2));
    println!("Top syscall bodies: NR CALLS Mcycles AVGcycles MAXcycles(boot)");
    for (n,c,t,m) in delta.into_iter().take(5) {
        println!("{:>4} {:>6} {:>7} {:>9} {:>15}", n,c,t as u64*256/1_000_000,t as u64*256/c as u64,m as u64*256);
    }
    *old = current;
}

fn draw(previous: &[CpuTimes], current: &[CpuTimes], old: &mut Vec<ProcessRow>) {
    let count = previous.len().min(current.len());
    let mut loads = Vec::with_capacity(count);
    let mut busy_sum = 0u64;
    for i in 0..count {
        let load = delta_usage(previous[i], current[i]);
        busy_sum += load as u64;
        loads.push(load);
    }
    let overall = if count == 0 { 0 } else { (busy_sum / count as u64) as u32 };
    let mem = read_meminfo();
    let processes = read_processes();

    print!("\x1b[2J\x1b[H");
    println!("Popug OS htop   CPUs: {}   Processes: {}   Ctrl+C: exit", count, processes.len());
    println!("CPU {} {:>3}.{}%", bar(overall, 32), overall / 10, overall % 10);

    for base in (0..count).step_by(8) {
        for cpu in base..core::cmp::min(base + 8, count) {
            let load = loads[cpu];
            print!(" C{:02}:{:>3}.{}%", cpu, load / 10, load % 10);
        }
        println!("");
    }

    let mem_pct = if mem.managed_kib == 0 {
        0
    } else {
        ((mem.used_kib.saturating_mul(1000)) / mem.managed_kib).min(1000) as u32
    };
    println!("");
    println!(
        "RAM installed: {} MiB   managed: {} MiB   used: {} MiB   free: {} MiB",
        mib(mem.total_kib), mib(mem.managed_kib), mib(mem.used_kib), mib(mem.free_kib)
    );
    println!("MEM {} {:>3}.{}% of managed", bar(mem_pct, 32), mem_pct / 10, mem_pct % 10);
    if mem.total_kib > mem.managed_kib {
        println!("     highmem not managed yet: {} MiB", mib(mem.total_kib - mem.managed_kib));
    }

    println!("");
    println!(" PID   PPID CPU S  CPU%   TICKS NAME");
    println!("----- ----- --- -  ------------------------------");
    for row in processes.iter().take(24) {
        let elapsed: u64 = previous.iter().zip(current.iter()).map(|(a,b)| b.user.wrapping_sub(a.user) as u64 + b.system.wrapping_sub(a.system) as u64 + b.idle.wrapping_sub(a.idle) as u64).sum();
        let delta = old.iter().find(|p| p.pid == row.pid).map(|p| row.ticks.wrapping_sub(p.ticks)).unwrap_or(0);
        let pct = if elapsed == 0 { 0 } else { delta as u64 * count as u64 * 1000 / elapsed };
        println!("{:>5} {:>5} {:>3} {} {:>3}.{} {:>7} {}", row.pid, row.ppid, row.cpu, row.state, pct/10, pct%10, row.ticks, row.name);
    }
    if processes.len() > 24 {
        println!("... {} more process(es)", processes.len() - 24);
    }
    *old = processes;
}

#[no_mangle]
pub extern "C" fn main() -> i32 {
    let mut previous = match read_cpu_snapshot() {
        Ok(v) => v,
        Err(_) => {
            println!("htop: cannot read /proc/stat");
            return 1;
        }
    };

    let mut old = read_processes();
    let mut profile = read_profile();
    let mut syscalls = read_syscalls();
    loop {
        unsafe { libfelix::syscall::sys_sleep(1000) };
        let current = match read_cpu_snapshot() {
            Ok(v) => v,
            Err(_) => {
                println!("htop: cannot read /proc/stat");
                return 1;
            }
        };
        draw(&previous, &current, &mut old);
        show_profile(&mut profile);
        show_syscalls(&mut syscalls);
        previous = current;
    }
}
