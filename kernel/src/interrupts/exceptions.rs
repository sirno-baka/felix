// exceptions.rs
//
// User-mode faults (CS.RPL == 3) kill the current task and schedule away.
// Kernel-mode faults halt the system (real bug).
//
// Naked stubs always either:
//   - never return (kernel panic path), or
//   - switch to a fresh CPUState from schedule() which has no error-code
//     on the stack, so iretd layout matches the timer/exit path.

use crate::filesystem::file::{ClosedFileDescriptor, FileDescriptor, PipeEnd};
use crate::multitasking::task::{CPUState, TASK_MANAGER};
use crate::net::SOCKET_TABLE;
use crate::pipe;
use crate::println;
use core::arch::asm;
use core::arch::naked_asm;

/// True if the interrupted code was in ring 3.
#[inline]
fn is_user_cs(cs: u32) -> bool {
    (cs & 3) == 3
}

#[inline]
fn read_cpu_state(esp: u32) -> CPUState {
    // x86 exception frames are byte-addressable and the CPU itself does not
    // require a 4-byte aligned ESP. Never create an aligned Rust reference to
    // an arbitrary hardware frame; copy it out with unaligned loads instead.
    unsafe { core::ptr::read_unaligned(esp as *const CPUState) }
}

fn close_descriptor(closed: ClosedFileDescriptor) {
    if !closed.last_open_ref {
        return;
    }
    match closed.desc {
        FileDescriptor::Socket { socket_id } => {
            SOCKET_TABLE.lock().free(socket_id);
        }
        FileDescriptor::Pipe { pipe_id, end } => match end {
            PipeEnd::Read => pipe::pipe_close_reader(pipe_id),
            PipeEnd::Write => pipe::pipe_close_writer(pipe_id),
        },
        FileDescriptor::UnixSocket { read_pipe, write_pipe } => {
            pipe::pipe_close_reader(read_pipe);
            pipe::pipe_close_writer(write_pipe);
        }
        FileDescriptor::Pty { pty_id, side } => {
            crate::tty::close_ref(pty_id, side);
        }
        _ => {}
    }
}

/// Mark current userspace task as zombie and switch to another task.
/// Mirrors `sys_exit` so pipes get EOF and the parent can `wait()`.
/// `exit_code` should be 128 + signal number (Unix convention).
fn kill_current_task(esp: u32, reason: &str, exit_code: i32) -> u32 {
    unsafe {
        let slot = TASK_MANAGER.get_current_slot() as usize;
        if slot == 0 {
            // Idle must never die this way
            println!("\n=== KERNEL BUG: fault in idle ({}) ===", reason);
            loop {
                asm!("hlt");
            }
        }

        println!(
            "[exc] task {} killed: {} (exit={})",
            slot, reason, exit_code
        );
        let leader = TASK_MANAGER.process_slot(slot);
        crate::syscalls::handler::sys_exit(leader, esp, exit_code)
    }
}

fn kernel_halt(name: &str, exception_esp: u32, eip: u32, cs: u32, eflags: u32) -> ! {
    let used_fb = crate::fb_panic::try_exception_fb(name, eip, cs, eflags);

    println!("\n=== KERNEL EXCEPTION: {} ===", name);
    println!("  EIP={:#x} CS={:#x} EFLAGS={:#b}", eip, cs, eflags);
    let slot = unsafe { TASK_MANAGER.get_current_slot() };
    let cpu = crate::smp::current_cpu_index();
    println!(
        "  cpu={} task={} exception_esp={:#x}",
        cpu, slot, exception_esp
    );
    if slot >= 0 {
        if let Some(task) = unsafe { TASK_MANAGER.tasks[slot as usize].as_ref() } {
            let top = task
                .stack_base
                .saturating_add(crate::multitasking::task::STACK_SIZE as u32);
            println!(
                "  pid={} tid={} kstack={:#x}..{:#x} saved={:#x}",
                task.pid, task.tid, task.stack_base, top, task.cpu_state_ptr
            );
        }
    }
    let s = read_cpu_state(exception_esp);
    println!(
        "  EAX={:#x} EBX={:#x} ECX={:#x} EDX={:#x} ESI={:#x} EDI={:#x} EBP={:#x}",
        s.eax, s.ebx, s.ecx, s.edx, s.esi, s.edi, s.ebp
    );
    println!("System halted");

    loop {
        unsafe {
            asm!("hlt");
        }
    }
}

fn kernel_halt_page_fault(eip: u32, cs: u32, eflags: u32, cr2: u32, exception_esp: u32) -> ! {
    let used_fb = crate::fb_panic::try_page_fault_fb(eip, cs, eflags, cr2);
    println!("\n=== KERNEL EXCEPTION: page_fault ===");
    println!("  CR2={:#x}", cr2);
    println!("  EIP={:#x} CS={:#x} EFLAGS={:#b}", eip, cs, eflags);
    let slot = unsafe { TASK_MANAGER.get_current_slot() };
    if slot >= 0 {
        if let Some(task) = unsafe { TASK_MANAGER.tasks[slot as usize].as_ref() } {
            let stack_end = task
                .stack_base
                .saturating_add(crate::multitasking::task::STACK_SIZE as u32);
            println!(
                "  task={} exception_esp={:#x} kernel_stack={:#x}..{:#x}",
                slot, exception_esp, task.stack_base, stack_end
            );
            if exception_esp < task.stack_base
                && exception_esp >= task.stack_base.saturating_sub(4096)
            {
                println!("  KERNEL STACK OVERFLOW");
            }
        }
    }
    println!("System halted");

    loop {
        unsafe {
            asm!("hlt");
        }
    }
}

/// Shared path: user → kill+schedule, kernel → halt.
fn handle_fault(name: &str, sig_exit: i32, esp: u32, eip: u32, cs: u32, eflags: u32) -> u32 {
    if is_user_cs(cs) {
        kill_current_task(esp, name, sig_exit)
    } else {
        kernel_halt(name, esp, eip, cs, eflags)
    }
}

// ==================== Naked stubs (timer-compatible layout) ====================
//
// Layout after pushes matches CPUState head so `mov esp, eax; pop…; iretd`
// works when handler returns a scheduled task's cpu_state_ptr.

macro_rules! exception_stub {
    ($naked_name:ident, $handler_name:ident) => {
        #[unsafe(naked)]
        pub extern "C" fn $naked_name() {
            unsafe {
                naked_asm!(
                    "cli",
                    "push ebp",
                    "push edi",
                    "push esi",
                    "push edx",
                    "push ecx",
                    "push ebx",
                    "push eax",
                    "cld",
                    "mov ax, 0x10",
                    "mov ds, ax",
                    "mov es, ax",
                    "push esp",
                    "call {handler}",
                    "add esp, 4",
                    "mov esp, eax",
                    "test edx, edx",
                    "jz 3f",
                    "call finish_kernel_handoff",
                    "3:",
                    // Restore DS/ES while the selected task's GPRs are still
                    // saved. Using CX after the pops corrupts userspace state.
                    "mov ax, [esp + 32]",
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
                    "pop eax",
                    "pop ebx",
                    "pop ecx",
                    "pop edx",
                    "pop esi",
                    "pop edi",
                    "pop ebp",
                    "iretd",
                    handler = sym $handler_name
                );
            }
        }
    };
}

// Stubs that the CPU pushes an error code for: discard it before the
// register save so the stack matches the no-error-code layout.
// (We never resume the faulting frame — only switch or halt.)
macro_rules! exception_stub_with_error_code {
    ($naked_name:ident, $handler_name:ident) => {
        #[unsafe(naked)]
        pub extern "C" fn $naked_name() {
            unsafe {
                naked_asm!(
                    "cli",
                    // error code is already on stack; drop it so layout matches
                    "add esp, 4",
                    "push ebp",
                    "push edi",
                    "push esi",
                    "push edx",
                    "push ecx",
                    "push ebx",
                    "push eax",
                    "cld",
                    "mov ax, 0x10",
                    "mov ds, ax",
                    "mov es, ax",
                    "push esp",
                    "call {handler}",
                    "add esp, 4",
                    "mov esp, eax",
                    "test edx, edx",
                    "jz 3f",
                    "call finish_kernel_handoff",
                    "3:",
                    "mov ax, [esp + 32]",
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
                    "pop eax",
                    "pop ebx",
                    "pop ecx",
                    "pop edx",
                    "pop esi",
                    "pop edi",
                    "pop ebp",
                    "iretd",
                    handler = sym $handler_name
                );
            }
        }
    };
}

// ---------- #DE Division Error (no error code) ----------
exception_stub!(div_error, div_error_handler);

#[unsafe(no_mangle)]
pub extern "C" fn div_error_handler(esp: u32) -> u64 {
    if is_user_cs(read_cpu_state(esp).cs) {
        let kernel = crate::multitasking::task::lock_kernel();
        crate::multitasking::task::set_kernel_lock_context(
            crate::multitasking::task::KERNEL_LOCK_CTX_EXCEPTION,
        );
        let next = div_error_handler_locked(esp);
        crate::multitasking::task::handoff_kernel_lock(kernel, next)
    } else {
        div_error_handler_locked(esp) as u64
    }
}

fn div_error_handler_locked(esp: u32) -> u32 {
    let state = read_cpu_state(esp);
    // Unix: SIGFPE → 128+8 = 136
    handle_fault("div_error", 136, esp, state.eip, state.cs, state.eflags)
}

// ---------- #UD Invalid Opcode (no error code) ----------
exception_stub!(invalid_opcode, invalid_opcode_handler);

#[unsafe(no_mangle)]
pub extern "C" fn invalid_opcode_handler(esp: u32) -> u64 {
    if is_user_cs(read_cpu_state(esp).cs) {
        let kernel = crate::multitasking::task::lock_kernel();
        crate::multitasking::task::set_kernel_lock_context(
            crate::multitasking::task::KERNEL_LOCK_CTX_EXCEPTION,
        );
        let next = invalid_opcode_handler_locked(esp);
        crate::multitasking::task::handoff_kernel_lock(kernel, next)
    } else {
        invalid_opcode_handler_locked(esp) as u64
    }
}

fn invalid_opcode_handler_locked(esp: u32) -> u32 {
    let state = read_cpu_state(esp);
    // SIGILL → 128+4 = 132
    handle_fault(
        "invalid_opcode",
        132,
        esp,
        state.eip,
        state.cs,
        state.eflags,
    )
}

// ---------- #GP General Protection (error code) ----------
exception_stub_with_error_code!(general_protection_fault, general_protection_fault_handler);

#[unsafe(no_mangle)]
pub extern "C" fn general_protection_fault_handler(esp: u32) -> u64 {
    if is_user_cs(read_cpu_state(esp).cs) {
        let kernel = crate::multitasking::task::lock_kernel();
        crate::multitasking::task::set_kernel_lock_context(
            crate::multitasking::task::KERNEL_LOCK_CTX_EXCEPTION,
        );
        let next = general_protection_fault_handler_locked(esp);
        crate::multitasking::task::handoff_kernel_lock(kernel, next)
    } else {
        general_protection_fault_handler_locked(esp) as u64
    }
}

fn general_protection_fault_handler_locked(esp: u32) -> u32 {
    let state = read_cpu_state(esp);
    // SIGSEGV → 128+11 = 139
    handle_fault(
        "general_protection_fault",
        139,
        esp,
        state.eip,
        state.cs,
        state.eflags,
    )
}

// ---------- #DF Double Fault (error code) ----------
exception_stub_with_error_code!(double_fault, double_fault_handler);

#[unsafe(no_mangle)]
pub extern "C" fn double_fault_handler(esp: u32) -> u64 {
    if is_user_cs(read_cpu_state(esp).cs) {
        let kernel = crate::multitasking::task::lock_kernel();
        crate::multitasking::task::set_kernel_lock_context(
            crate::multitasking::task::KERNEL_LOCK_CTX_EXCEPTION,
        );
        let next = double_fault_handler_locked(esp);
        crate::multitasking::task::handoff_kernel_lock(kernel, next)
    } else {
        double_fault_handler_locked(esp) as u64
    }
}

fn double_fault_handler_locked(esp: u32) -> u32 {
    // Double fault is almost always fatal even from user context
    let state = read_cpu_state(esp);
    if is_user_cs(state.cs) {
        kill_current_task(esp, "double_fault", 139)
    } else {
        kernel_halt("double_fault", esp, state.eip, state.cs, state.eflags)
    }
}

// ---------- generic (no error code) ----------
exception_stub!(generic_handler, generic_handler_handler);

#[unsafe(no_mangle)]
pub extern "C" fn generic_handler_handler(esp: u32) -> u64 {
    if is_user_cs(read_cpu_state(esp).cs) {
        let kernel = crate::multitasking::task::lock_kernel();
        crate::multitasking::task::set_kernel_lock_context(
            crate::multitasking::task::KERNEL_LOCK_CTX_EXCEPTION,
        );
        let next = generic_handler_handler_locked(esp);
        crate::multitasking::task::handoff_kernel_lock(kernel, next)
    } else {
        generic_handler_handler_locked(esp) as u64
    }
}

fn generic_handler_handler_locked(esp: u32) -> u32 {
    let state = read_cpu_state(esp);
    handle_fault("generic", 139, esp, state.eip, state.cs, state.eflags)
}

// ---------- #PF Page Fault (error code) ----------
exception_stub_with_error_code!(page_fault, page_fault_handler);

#[unsafe(no_mangle)]
pub extern "C" fn page_fault_handler(esp: u32) -> u64 {
    if is_user_cs(read_cpu_state(esp).cs) {
        let kernel = crate::multitasking::task::lock_kernel();
        crate::multitasking::task::set_kernel_lock_context(
            crate::multitasking::task::KERNEL_LOCK_CTX_EXCEPTION,
        );
        let next = page_fault_handler_locked(esp);
        crate::multitasking::task::handoff_kernel_lock(kernel, next)
    } else {
        page_fault_handler_locked(esp) as u64
    }
}

fn page_fault_handler_locked(esp: u32) -> u32 {
    // After dropping error code + pushing regs, `esp` points at a CPUState-shaped frame.
    let state = read_cpu_state(esp);

    let cr2: u32;
    unsafe {
        asm!("mov {}, cr2", out(reg) cr2);
    }

    if is_user_cs(state.cs) {
        let slot = unsafe { TASK_MANAGER.get_current_slot() as usize };
        let (kstack, heap, mmap) = unsafe {
            TASK_MANAGER
                .tasks
                .get(slot)
                .and_then(|t| t.as_ref())
                .map(|t| (t.stack_base, t.heap_next, t.mmap_next))
                .unwrap_or((0, 0, 0))
        };
        println!(
            "PAGE FAULT (user)! CR2={:#x} EIP={:#x} CS={:#x} EFLAGS={:#x}",
            cr2, state.eip, state.cs, state.eflags
        );
        println!(
            "  EAX={:#x} EBX={:#x} ECX={:#x} EDX={:#x}",
            state.eax, state.ebx, state.ecx, state.edx
        );
        println!(
            "  ESI={:#x} EDI={:#x} EBP={:#x} ESP={:#x} SS={:#x}",
            state.esi, state.edi, state.ebp, state.esp, state.ss
        );
        println!(
            "  task={} kstack_base={:#x} heap_next={:#x} mmap_next={:#x}",
            slot, kstack, heap, mmap
        );
        println!(
            "  user_stack~[ESP-64K .. ESP] = [{:#x} .. {:#x}]",
            state.esp.saturating_sub(64 * 1024),
            state.esp
        );
        // SIGSEGV → 128+11 = 139
        kill_current_task(esp, "page_fault", 139)
    } else {
        kernel_halt_page_fault(state.eip, state.cs, state.eflags, cr2, esp)
    }
}
