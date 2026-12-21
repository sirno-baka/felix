use crate::drivers::keyboard_buffer::KEYBOARD_BUFFER;
use crate::drivers::pic::PICS;
use crate::filesystem::VFS;
use crate::filesystem::file::{
    ClosedFileDescriptor, DeviceKind, FileDescriptor, FileDescriptorTable, FileMode, PipeEnd,
    PtySide,
};
use crate::filesystem::vfs::{Metadata, RenameError};
use crate::memory::allocator::ALLOCATOR;
use crate::memory::paging::{
    KERNEL_MMIO_BASE, PAGE_SIZE, PAGING, PDEFlags, PTEFlags, PageDirectory, PhysAddr, VirtAddr,
    copy_kernel_mappings,
};
use crate::multitasking::task::{
    CPUState, MAX_TASKS, TASK_MANAGER, Task, TaskState, USER_HEAP_BASE, USER_THREAD_STACK_BASE,
    USER_THREAD_STACK_PAGES, USER_THREAD_STACK_STRIDE,
};
use crate::net::{AF_INET, SOCK_DGRAM, SOCK_STREAM, SOCKET_TABLE, SockAddrIn, SocketState};
use crate::{pipe, utils};
use crate::{print, println};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::arch::asm;
use core::arch::naked_asm;
use core::ffi::CStr;
use core::net::Ipv4Addr;
use core::ops::Deref;
use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};

pub const SYSCALL_INT: u8 = 0x80;

fn add_socket_wait(mask: &mut [u32; crate::drivers::net::READY_WORDS], socket_id: usize) -> bool {
    if socket_id == 0 || socket_id > crate::drivers::net::READY_WORDS * 32 {
        return false;
    }
    let bit = socket_id - 1;
    mask[bit / 32] |= 1u32 << (bit & 31);
    true
}

unsafe fn prepare_network_wait(
    thread_slot: usize,
    state: &CPUState,
    reason: crate::multitasking::task::WaitReason,
) {
    if !matches!(
        reason,
        crate::multitasking::task::WaitReason::Socket | crate::multitasking::task::WaitReason::Poll
    ) {
        return;
    }

    let process_slot = TASK_MANAGER.process_slot(thread_slot);
    let mut read = [0u32; crate::drivers::net::READY_WORDS];
    let mut write = [0u32; crate::drivers::net::READY_WORDS];
    let mut any = false;
    let mut poll_periodic = false;

    if reason == crate::multitasking::task::WaitReason::Poll {
        let fds = state.ebx as *const PollFd;
        let nfds = (state.ecx as usize).min(64);
        if fds.is_null() && nfds != 0 {
            any = true;
        } else if let Some(process) = TASK_MANAGER.tasks[process_slot].as_ref() {
            for index in 0..nfds {
                let pollfd = &*fds.add(index);
                if pollfd.fd < 0 {
                    continue;
                }
                let Some(descriptor) = process.fd_table.get(pollfd.fd as usize) else {
                    continue;
                };
                let FileDescriptor::Socket { socket_id } = descriptor else {
                    poll_periodic = true;
                    continue;
                };
                let mut represented = true;
                if pollfd.events & (POLLIN | POLLHUP | POLLERR) != 0 {
                    represented &= add_socket_wait(&mut read, *socket_id);
                }
                if pollfd.events & (POLLOUT | POLLHUP | POLLERR) != 0 {
                    represented &= add_socket_wait(&mut write, *socket_id);
                }
                any |= !represented;
            }
        } else {
            any = true;
        }
    } else {
        let fd = state.ebx as usize;
        let socket_id = TASK_MANAGER.tasks[process_slot]
            .as_ref()
            .and_then(|process| process.fd_table.get(fd))
            .and_then(|descriptor| match descriptor {
                FileDescriptor::Socket { socket_id } => Some(*socket_id),
                _ => None,
            });
        if let Some(socket_id) = socket_id {
            let represented = match state.eax {
                crate::syscalls::SYS_WRITE
                | crate::syscalls::SYS_SENDTO
                | crate::syscalls::SYS_CONNECT => add_socket_wait(&mut write, socket_id),
                _ => add_socket_wait(&mut read, socket_id),
            };
            any = !represented;
        } else {
            any = true;
        }
    }

    if let Some(task) = TASK_MANAGER.tasks[thread_slot].as_mut() {
        task.network_wait_read = read;
        task.network_wait_write = write;
        task.network_wait_any = any;
        task.poll_periodic = poll_periodic;
    }
}

fn block_and_restart(
    thread_slot: usize,
    esp: u32,
    reason: crate::multitasking::task::WaitReason,
) -> u32 {
    unsafe {
        let state = &mut *(esp as *mut CPUState);
        // `int 0x80` is two bytes. Resume at the instruction itself so the
        // syscall rechecks its condition after the wait queue wakes the task.
        state.eip = state.eip.wrapping_sub(2);
        let trace_kind = match reason {
            crate::multitasking::task::WaitReason::Socket => {
                Some(crate::observability::TRACE_SOCKET_BLOCK)
            }
            crate::multitasking::task::WaitReason::Poll => {
                Some(crate::observability::TRACE_POLL_BLOCK)
            }
            _ => None,
        };
        if let Some(kind) = trace_kind {
            crate::observability::trace_on_cpu(
                crate::multitasking::task::kernel_lock_owner_cpu(),
                kind,
                thread_slot as u32,
                state.eax,
                0,
                0,
            );
        }
        if let Some(task) = TASK_MANAGER.tasks[thread_slot].as_mut() {
            task.block(reason);
        }
        prepare_network_wait(thread_slot, state, reason);
        TASK_MANAGER.schedule(esp as *mut CPUState) as u32
    }
}

#[unsafe(naked)]
pub extern "C" fn syscall() {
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
            // Run Rust kernel code with kernel data selectors. EAX is already
            // saved, so AX is safe as scratch here.
            "mov ax, 0x10",
            "mov ds, ax",
            "mov es, ax",
            "push esp",
            "call syscall_handler",
            "add esp, 4",
            // Возвращаем новый esp (handler может вернуть тот же)
            "mov esp, eax",
            "test edx, edx",
            "jz 3f",
            "call finish_kernel_handoff",
            "3:",
            // A syscall may exit/sleep and return a different task's CPUState.
            // Select data segments from that task's saved CS before restoring
            // its GPRs, so no user register is clobbered on the way to iretd.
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
            // Восстанавливаем регистры
            "pop eax",
            "pop ebx",
            "pop ecx",
            "pop edx",
            "pop esi",
            "pop edi",
            "pop ebp",
            // НЕ делать sti перед iretd:
            // user eflags (0x202) уже с IF=1, iretd сам включит прерывания.
            "iretd"
        );
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn syscall_handler(esp: u32) -> u64 {
    let _profile = crate::observability::profile(3);
    let number = unsafe { (*(esp as *const CPUState)).eax };
    crate::smp::trace_syscall(number, 1);

    let kernel = { let _wait = crate::observability::profile(2); crate::multitasking::task::lock_kernel() };
    crate::multitasking::task::set_kernel_lock_context(
        crate::multitasking::task::KERNEL_LOCK_CTX_SYSCALL,
    );
    crate::maybe_flush_system_log();
    // Signal delivery from an AP timer only marks a process dead and queues
    // resource teardown. Finish that work here, in normal syscall context,
    // rather than while an interrupt handler owns the giant kernel lock.
    crate::signal::drain_deferred_cleanup();
    crate::smp::trace_syscall(number, 2);
    let next = { let _number_profile = crate::observability::syscall_profile(number); syscall_handler_locked(esp) };
    let next = crate::signal::deliver_pending(next);
    crate::multitasking::task::handoff_kernel_lock(kernel, next)
}

fn syscall_handler_locked(esp: u32) -> u32 {
    let state = unsafe { &mut *(esp as *mut CPUState) };

    let syscall_num = state.eax;

    // Фиксируем текущий таск ОДИН раз (чтобы таймер не успел переключить)
    let thread_slot = unsafe { TASK_MANAGER.get_current_slot() } as usize;
    // Most syscalls operate on process-wide state.  Non-leader threads are
    // redirected to their group leader, while scheduling/exit use thread_slot.
    let current_slot = unsafe { TASK_MANAGER.process_slot(thread_slot) };
    let trace_reqwest = unsafe {
        TASK_MANAGER.tasks[current_slot]
            .as_ref()
            .map_or(false, |t| t.name.starts_with(b"123-smoke"))
    };
    if trace_reqwest {
        crate::debugln!(
            "[reqtrace] enter tslot={} pslot={} n={} frame={:#x} ueip={:#x} uesp={:#x}",
            thread_slot,
            current_slot,
            syscall_num,
            esp,
            state.eip,
            state.esp
        );
    }

    // A sibling can terminate/stop us while we wait for the kernel lock.
    if unsafe {
        TASK_MANAGER.tasks[thread_slot]
            .as_ref()
            .is_none_or(|t| !t.running || t.thread_exited || t.zombie)
    } {
        return unsafe { TASK_MANAGER.schedule(esp as *mut CPUState) as u32 };
    }

    // A detached thread cannot free the kernel stack it is currently using.
    // Reclaim it on the next syscall made from another task instead.
    unsafe {
        TASK_MANAGER.reap_detached_threads();
    }

    // exit must switch to another task — never return to the dead one.
    // SYS_EXIT is the legacy status=0 form; EXIT_GROUP carries status in ebx.
    if syscall_num == crate::syscalls::SYS_EXIT {
        return sys_thread_exit(thread_slot, esp, 0);
    }
    if syscall_num == crate::syscalls::SYS_EXIT_GROUP {
        return sys_exit(current_slot, esp, state.ebx as i32);
    }
    if syscall_num == crate::syscalls::SYS_THREAD_EXIT {
        return sys_thread_exit(thread_slot, esp, state.ebx);
    }
    if syscall_num == crate::syscalls::SYS_FORK {
        state.eax=sys_fork(current_slot,thread_slot,state) as u32;
        return esp;
    }
    if syscall_num == crate::syscalls::SYS_SCHED_YIELD {
        state.eax = 0;
        return unsafe { TASK_MANAGER.schedule(esp as *mut CPUState) as u32 };
    }
    if syscall_num == crate::syscalls::SYS_NANOSLEEP {
        return sys_nanosleep_block(
            thread_slot,
            esp,
            state.ebx as *const TimeSpec,
            state.ecx as *mut TimeSpec,
        );
    }
    if syscall_num == crate::syscalls::SYS_FUTEX {
        return sys_futex(
            thread_slot,
            esp,
            state.ebx as *mut u32,
            state.ecx,
            state.edx,
            state.esi as *const TimeSpec,
        );
    }
    if syscall_num == crate::syscalls::SYS_WAIT {
        let result = sys_wait_status(
            current_slot,
            state.ebx as i32,
            state.ecx as *mut i32,
            state.edx,
        );
        let caller_pid = unsafe { TASK_MANAGER.tasks[current_slot].as_ref().map(|t| t.pid).unwrap_or(-1) };
        crate::observability::record_wait(current_slot, caller_pid, state.ebx as i32, state.edx, result);
        if result == EAGAIN {
            return block_and_restart(
                thread_slot,
                esp,
                crate::multitasking::task::WaitReason::Child,
            );
        }
        state.eax = result as u32;
        return esp;
    }
    if syscall_num == crate::syscalls::SYS_THREAD_JOIN {
        let result = sys_thread_join(
            current_slot,
            thread_slot,
            state.ebx as i32,
            state.ecx as *mut u32,
        );
        if result == EAGAIN {
            return block_and_restart(
                thread_slot,
                esp,
                crate::multitasking::task::WaitReason::Thread,
            );
        }
        state.eax = result as u32;
        return esp;
    }
    if syscall_num == crate::syscalls::SYS_EXECVE {
        // Replacing an address space while sibling threads can still execute in
        // it is unsafe.  Match the useful Linux rule incrementally: only a
        // single-threaded leader may exec until sibling teardown is wired in.
        if thread_slot != current_slot
            || unsafe { TASK_MANAGER.live_thread_count(current_slot) } != 1
            || !unsafe { TASK_MANAGER.siblings_quiescent(current_slot) }
        {
            state.eax = EBUSY as u32;
            return esp;
        }
        return match sys_execve_path(
            current_slot,
            state.ebx as *const u8,
            state.ecx as *const *const u8,
            state.edx as *const *const u8,
        ) {
            Some(new_esp) => new_esp,
            None => {
                state.eax = usize::MAX as u32;
                esp
            }
        };
    }

    let ret = match syscall_num {
        // === File descriptors ===
        crate::syscalls::SYS_OPEN => {
            sys_open(current_slot, state.ebx as *const u8, state.ecx as usize, state.edx)
        }
        crate::syscalls::SYS_READ => sys_read(
            current_slot,
            state.ebx as usize,
            state.ecx as *mut u8,
            state.edx as usize,
        ),
        crate::syscalls::SYS_WRITE => sys_write(
            current_slot,
            state.ebx as usize,
            state.ecx as *const u8,
            state.edx as usize,
        ),
        crate::syscalls::SYS_CLOSE => sys_close(current_slot, state.ebx as usize),
        crate::syscalls::SYS_FTRUNCATE => {
            sys_ftruncate(current_slot, state.ebx as usize, state.ecx as u64)
        }
        crate::syscalls::SYS_FSYNC => sys_fsync(current_slot, state.ebx as usize),
        crate::syscalls::SYS_LSEEK => sys_lseek(
            current_slot,
            state.ebx as usize,
            state.ecx as i32,
            state.edx as u32,
        ),
        crate::syscalls::SYS_BRK => sys_brk(current_slot, state.ebx),
        crate::syscalls::SYS_MMAP => sys_mmap_old(current_slot, state.ebx as *const MmapArgStruct),
        crate::syscalls::SYS_MMAP2 => sys_mmap2(
            current_slot,
            state.ebx,
            state.ecx as usize,
            state.edx,
            state.esi,
            state.edi as i32,
            state.ebp,
        ),
        crate::syscalls::SYS_MUNMAP => sys_munmap(current_slot, state.ebx, state.ecx as usize),
        crate::syscalls::SYS_MPROTECT => {
            sys_mprotect(current_slot, state.ebx, state.ecx as usize, state.edx)
        }
        crate::syscalls::SYS_MSYNC => {
            sys_msync(current_slot, state.ebx, state.ecx as usize, state.edx)
        }
        crate::syscalls::SYS_IOCTL => {
            sys_ioctl(current_slot, state.ebx as usize, state.ecx, state.edx)
        }
        crate::syscalls::SYS_FSTAT64 => {
            sys_fstat64(current_slot, state.ebx as usize, state.ecx as *mut Stat64)
        }
        crate::syscalls::SYS_STAT64 => sys_stat64(
            current_slot,
            state.ebx as *const u8,
            state.ecx as *mut Stat64,
        ),
        crate::syscalls::SYS_GETDENTS64 => sys_getdents64(
            current_slot,
            state.ebx as usize,
            state.ecx as *mut u8,
            state.edx as usize,
        ),

        // === Filesystem / process ===
        crate::syscalls::SYS_MKDIR => sys_mkdir(current_slot, state.ebx as *const u8, state.ecx),
        crate::syscalls::SYS_RMDIR => sys_rmdir(current_slot, state.ebx as *const u8),
        crate::syscalls::SYS_CHMOD => sys_chmod(current_slot, state.ebx as *const u8, state.ecx),
        crate::syscalls::SYS_FCHMOD => sys_fchmod(current_slot, state.ebx as usize, state.ecx),
        crate::syscalls::SYS_CHOWN => sys_chown(current_slot, state.ebx as *const u8, state.ecx, state.edx),
        crate::syscalls::SYS_FCHOWN => sys_fchown(current_slot, state.ebx as usize, state.ecx, state.edx),
        crate::syscalls::SYS_UMASK => sys_umask(current_slot, state.ebx),
        crate::syscalls::SYS_UNLINK => sys_unlink(current_slot, state.ebx as *const u8),
        crate::syscalls::SYS_RENAME => {
            sys_rename(current_slot, state.ebx as *const u8, state.ecx as *const u8)
        }
        crate::syscalls::SYS_CHDIR => sys_chdir(current_slot, state.ebx as *const u8),
        crate::syscalls::SYS_GETCWD => {
            sys_getcwd(current_slot, state.ebx as *mut u8, state.ecx as usize)
        }
        crate::syscalls::SYS_GETPID => sys_getpid(current_slot),
        crate::syscalls::SYS_GETTID => unsafe {
            TASK_MANAGER
                .tasks
                .get(thread_slot)
                .and_then(|t| t.as_ref())
                .map(|t| t.tid as usize)
                .unwrap_or(usize::MAX)
        },
        crate::syscalls::SYS_GETPPID => sys_getppid(current_slot),
        crate::syscalls::SYS_GETPGRP => sys_getpgrp(current_slot),
        crate::syscalls::SYS_GETPGID => sys_getpgid(current_slot, state.ebx as i32),
        crate::syscalls::SYS_GETSID => sys_getsid(current_slot, state.ebx as i32),
        crate::syscalls::SYS_SETPGID => {
            sys_setpgid(current_slot, state.ebx as i32, state.ecx as i32)
        }
        crate::syscalls::SYS_SETSID => sys_setsid(current_slot),
        crate::syscalls::SYS_DUP => sys_dup(current_slot, state.ebx as usize),
        crate::syscalls::SYS_GETTIMEOFDAY => sys_gettimeofday(state.ebx as *mut TimeVal),
        crate::syscalls::SYS_CLOCK_GETTIME => {
            sys_clock_gettime(state.ebx as i32, state.ecx as *mut TimeSpec)
        }
        crate::syscalls::SYS_GETRANDOM => {
            sys_getrandom(state.ebx as *mut u8, state.ecx as usize, state.edx as u32)
        }
        crate::syscalls::SYS_NANOSLEEP => unreachable!(),
        crate::syscalls::SYS_TTY_SETFG => sys_tty_setfg(current_slot, state.ebx as i32),
        crate::syscalls::SYS_TTY_GETFG => sys_tty_getfg(current_slot),
        crate::syscalls::SYS_MOUNT => sys_mount(
            current_slot,
            state.ebx as *const u8,
            state.ecx as *const u8,
            state.edx as *const MountArgsUser,
        ),
        crate::syscalls::SYS_UMOUNT2 => {
            sys_umount2(current_slot, state.ebx as *const u8, state.ecx as u32)
        }
        crate::syscalls::SYS_MOUNT_LIST => {
            sys_mount_list(state.ebx as *mut MountInfoUser, state.ecx as usize)
        }
        crate::syscalls::SYS_SPAWN => {
            let params = read_exec_params(state.edx as *const ExecParamsUser);
            sys_spawn(
                current_slot,
                state.ebx as *const u8,
                state.ecx as usize,
                params.stdin,
                params.stdout,
                params.stderr,
                &params.argv,
                &params.envp,
                params.pgid,
                params.foreground,
            )
        }
        crate::syscalls::SYS_SPAWN_PATH => {
            crate::smp::trace_kernel_work(crate::smp::KernelWork::SpawnArgs, 0);
            let params = read_exec_params(state.edx as *const ExecParamsUser);
            sys_spawn_path(
                current_slot,
                state.ebx as *const u8,
                params.stdin,
                params.stdout,
                params.stderr,
                &params.argv,
                &params.envp,
                params.pgid,
                params.foreground,
            )
        }
        crate::syscalls::SYS_REBOOT => sys_reboot(),
        crate::syscalls::SYS_POWEROFF => sys_poweroff(),
        // Linux i386 waitpid(pid, status, options).
        crate::syscalls::SYS_WAIT => unreachable!(),
        crate::syscalls::SYS_TASK_LIST => {
            sys_task_list(state.ebx as *mut TaskInfoUser, state.ecx as usize)
        }
        crate::syscalls::SYS_THREAD_CREATE => sys_thread_create(current_slot, state.ebx, state.ecx),
        crate::syscalls::SYS_THREAD_JOIN => unreachable!(),
        crate::syscalls::SYS_THREAD_DETACH => {
            sys_thread_detach(current_slot, thread_slot, state.ebx as i32)
        }
        crate::syscalls::SYS_TLS_GET => unsafe {
            TASK_MANAGER.tasks[thread_slot]
                .as_ref()
                .map_or(0, |task| task.tls_ptr as usize)
        },
        crate::syscalls::SYS_TLS_SET => unsafe {
            if let Some(task) = TASK_MANAGER.tasks[thread_slot].as_mut() {
                task.tls_ptr = state.ebx;
                0
            } else {
                ESRCH
            }
        },
        crate::syscalls::SYS_KILL => sys_kill(current_slot, state.ebx as i32, state.ecx as u32),
        crate::syscalls::SYS_SIGACTION => sys_sigaction(
            current_slot,
            state.ebx as u32,
            state.ecx as *const SigActionUser,
            state.edx as *mut SigActionUser,
        ),
        crate::syscalls::SYS_SIGPENDING => sys_sigpending(current_slot,state.ebx as *mut u32),
        crate::syscalls::SYS_RT_SIGPROCMASK => sys_sigprocmask(current_slot,state.ebx as i32,state.ecx as *const u32,state.edx as *mut u32,state.esi as usize),
        crate::syscalls::SYS_PIPE => sys_pipe(current_slot, state.ebx as *mut u32),
        crate::syscalls::SYS_OPENPTY => sys_openpty(current_slot, state.ebx as *mut u32),
        crate::syscalls::SYS_DUP2 => sys_dup2(current_slot, state.ebx as usize, state.ecx as usize),
        crate::syscalls::SYS_FCNTL => sys_fcntl(
            current_slot,
            state.ebx as usize,
            state.ecx as u32,
            state.edx as u32,
        ),
        crate::syscalls::SYS_POLL => sys_poll(
            current_slot,
            state.ebx as *mut PollFd,
            state.ecx as usize,
            state.edx as i32,
        ),
        crate::syscalls::SYS_LS => sys_ls(
            current_slot,
            state.ebx as *const u8,
            state.ecx as *mut u8,
            state.edx as usize,
        ),
        // === Memory ===
        crate::syscalls::SYS_MALLOC => {
            let size = state.ebx as usize;
            // Cap align: garbage/huge align would jump heap_next by megabytes per call.
            let align_raw = state.ecx as usize;
            let align = if align_raw == 0 {
                8
            } else {
                align_raw.next_power_of_two().max(8).min(4096)
            };

            // Use the slot fixed at syscall entry (not re-fetched) so a timer
            // cannot race us onto another task mid-handler.
            if current_slot == 0 || current_slot >= MAX_TASKS as usize {
                println!("[malloc] bad slot={}", current_slot);
                0
            } else if unsafe { TASK_MANAGER.tasks[current_slot].is_none() } {
                println!("[malloc] no task slot={}", current_slot);
                0
            } else {
                unsafe {
                    let task = TASK_MANAGER.tasks[current_slot].as_mut().unwrap();
                    let mut start = task.heap_next;
                    // Every process owns a separate page directory, so all tasks can
                    // safely use the same user virtual heap base.
                    let heap_base = USER_HEAP_BASE;
                    let heap_limit = heap_base.wrapping_add(128 * 1024 * 1024); // 128 MiB soft cap
                    if start < heap_base {
                        start = heap_base;
                        task.heap_next = heap_base;
                    }

                    let align_mask = (align - 1) as u32;
                    start = (start + align_mask) & !align_mask;

                    let used = start.saturating_sub(heap_base) as usize;
                    if size > 0
                        && (start.saturating_add(size as u32) > heap_limit
                            || used.saturating_add(size) > 128 * 1024 * 1024)
                    {
                        println!(
                            "[malloc] OOM slot={} size={} align={} heap_next={:#x} base={:#x} used={}",
                            current_slot, size, align, start, heap_base, used
                        );
                        0
                    } else if size > 0 {
                        // Log suspicious large single allocs (helps catch runaway growth).
                        if size >= 256 * 1024 {
                            println!(
                                "[malloc] large slot={} size={} used={} → {:#x}",
                                current_slot, size, used, start
                            );
                        }
                        let page_size = crate::memory::paging::PAGE_SIZE as u32;
                        let start_page = start & !(page_size - 1);
                        let end = start + size as u32;
                        let end_page = (end + page_size - 1) & !(page_size - 1);

                        let mut addr = start_page;
                        while addr < end_page {
                            let need_map = task.page_refcounts.inc(addr);
                            if need_map {
                                task.pd_mut().alloc_and_map_user_page(addr);
                            }
                            addr += page_size;
                        }

                        // A large memset is a useful corruption tripwire: no
                        // userspace PTE may ever alias this task's kernel stack
                        // or page directory. Check before touching the payload.
                        if size >= 256 * 1024 {
                            let kstack_phys =
                                task.stack_base - crate::memory::paging::KERNEL_OFFSET;
                            let kstack_end =
                                kstack_phys + crate::multitasking::task::STACK_SIZE as u32;
                            let mut check = start_page;
                            while check < end_page {
                                if let Some(phys) = task.pd().translate(check) {
                                    let page_phys = phys & !(page_size - 1);
                                    if page_phys >= kstack_phys && page_phys < kstack_end {
                                        println!(
                                            "[malloc] FATAL alias slot={} va={:#x} phys={:#x} kstack={:#x}..{:#x}",
                                            current_slot, check, page_phys, kstack_phys, kstack_end
                                        );
                                        panic!("userspace heap aliases kernel stack");
                                    }
                                    if page_phys == task.page_dir_phys {
                                        println!(
                                            "[malloc] FATAL alias slot={} va={:#x} phys={:#x} page_dir",
                                            current_slot, check, page_phys
                                        );
                                        panic!("userspace heap aliases page directory");
                                    }
                                }
                                check += page_size;
                            }
                        }
                        // New frames are zeroed in alloc_and_map_user_page.
                        // A bulk write_bytes over an 18 MiB reqwest body holds
                        // KERNEL_LOCK with IF=0 and starves connect/poll/Ctrl+C.
                        task.heap_next = start + size as u32;
                        start as usize
                    } else {
                        start as usize
                    }
                }
            }
        }

        crate::syscalls::SYS_REALLOC => {
            let old_ptr = state.ebx;
            let old_size = state.ecx as usize;
            let new_size = state.edx as usize;
            // Use slot fixed at syscall entry (same as SYS_MALLOC).
            if current_slot == 0 || current_slot >= MAX_TASKS as usize {
                0
            } else {
                unsafe {
                    let task = TASK_MANAGER.tasks[current_slot].as_mut().unwrap();

                    // Аллоцируем новый блок
                    let mut new_start = task.heap_next;
                    let align_mask = 7u32;
                    new_start = (new_start + align_mask) & !align_mask;

                    if new_size > 0 {
                        let page_size = crate::memory::paging::PAGE_SIZE as u32;
                        let start_page = new_start & !(page_size - 1);
                        let end = new_start + new_size as u32;
                        let end_page = (end + page_size - 1) & !(page_size - 1);

                        let mut addr = start_page;
                        while addr < end_page {
                            let need_map = task.page_refcounts.inc(addr);
                            if need_map {
                                task.pd_mut().alloc_and_map_user_page(addr);
                            }
                            addr += page_size;
                        }

                        core::ptr::write_bytes(new_start as *mut u8, 0, new_size);

                        if old_ptr != 0 && old_size > 0 {
                            let copy_len = old_size.min(new_size);
                            core::ptr::copy_nonoverlapping(
                                old_ptr as *const u8,
                                new_start as *mut u8,
                                copy_len,
                            );
                        }
                    }

                    task.heap_next = new_start + new_size as u32;

                    // Bump allocator: do NOT unmap the old range. Pages are shared
                    // by many live blocks; unmapping on realloc free corrupts them
                    // (user PF at low CR2 like 0xa0 / 0x20). Heap only grows.
                    new_start as usize
                }
            }
        }

        crate::syscalls::SYS_FREE => {
            // Bump allocator: pure no-op. Never unmap.
            // Unmapping on free was the root of PAGE_FAULT (user) CR2=0x20/0xa0:
            // pages are shared by many live Vec/String blocks; refcount hits 0
            // while other allocations still point into the same page.
            let _ = (state.ebx, state.ecx, state.edx);
            0
        }
        // === Sockets ===
        crate::syscalls::SYS_SOCKET => sys_socket(
            current_slot,
            state.ebx as u16,
            state.ecx as u16,
            state.edx as u8,
        ),
        crate::syscalls::SYS_SOCKETPAIR => sys_socketpair(
            current_slot,
            state.ebx as u16,
            state.ecx as u16,
            state.edx as u8,
            state.esi as *mut i32,
        ),
        crate::syscalls::SYS_BIND => sys_bind(
            current_slot,
            state.ebx as usize,
            state.ecx as *const u8,
            state.edx as usize,
        ),
        crate::syscalls::SYS_LISTEN => {
            sys_listen(current_slot, state.ebx as usize, state.ecx as usize)
        }
        crate::syscalls::SYS_ACCEPT4 => sys_accept4(
            current_slot,
            state.ebx as usize,
            state.ecx as *mut u8,
            state.edx as *mut u32,
            0,
        ),
        crate::syscalls::SYS_CONNECT => sys_connect(
            current_slot,
            state.ebx as usize,
            state.ecx as *const u8,
            state.edx as usize,
        ),
        crate::syscalls::SYS_GETSOCKOPT => sys_getsockopt(
            current_slot,state.ebx as usize,state.ecx as i32,state.edx as i32,state.esi as *mut i32,state.edi as *mut u32,
        ),
        crate::syscalls::SYS_SETSOCKOPT => sys_setsockopt(
            current_slot,state.ebx as usize,state.ecx as i32,state.edx as i32,state.esi as *const i32,state.edi as usize,
        ),
        crate::syscalls::SYS_GETSOCKNAME => sys_getsockname(
            current_slot,
            state.ebx as usize,
            state.ecx as *mut u8,
            state.edx as *mut u32,
        ),
        crate::syscalls::SYS_GETPEERNAME => sys_getpeername(
            current_slot,
            state.ebx as usize,
            state.ecx as *mut u8,
            state.edx as *mut u32,
        ),
        crate::syscalls::SYS_SENDTO => sys_sendto(
            current_slot,
            state.ebx as usize,
            state.ecx as *const u8,
            state.edx as usize,
        ),
        crate::syscalls::SYS_RECVFROM => sys_recvfrom(
            current_slot,
            state.ebx as usize,
            state.ecx as *mut u8,
            state.edx as usize,
        ),
        crate::syscalls::SYS_SHUTDOWN => {
            sys_shutdown(current_slot, state.ebx as usize, state.ecx as u32)
        }

        // === Window manager ===
        crate::syscalls::SYS_WM_CREATE => {
            sys_wm_create(current_slot, state.ebx as *const WmCreateArgs)
        }
        crate::syscalls::SYS_WM_DESTROY => sys_wm_destroy(state.ebx),
        crate::syscalls::SYS_WM_MOVE => sys_wm_move(state.ebx, state.ecx as i32, state.edx as i32),
        crate::syscalls::SYS_WM_INFO => {
            sys_wm_info(state.ebx, state.ecx as *mut crate::drivers::wm::WindowInfo)
        }
        crate::syscalls::SYS_WM_FLIP => {
            // Window flips can copy and compose megabytes. Keeping IF=0 for
            // the whole int 0x80 made mouse/keyboard IRQ latency track video
            // frame time. While interrupted in ring0 timer_may_schedule()
            // refuses task switches, so the current user CR3 remains stable.
            unsafe {
                asm!("sti");
            }
            let ret = sys_wm_flip(state.ebx, state.ecx as *const u8, state.edx as usize);
            unsafe {
                asm!("cli");
            }
            ret
        }
        crate::syscalls::SYS_WM_FOCUS => sys_wm_focus(state.ebx),
        crate::syscalls::SYS_WM_SCREEN => sys_wm_screen(state.ebx as *mut u32),
        crate::syscalls::SYS_MOUSE_STATE => {
            sys_mouse_state(state.ebx as *mut crate::drivers::mouse::MouseState)
        }
        crate::syscalls::SYS_WM_POLL => sys_wm_poll(
            state.ebx,
            state.ecx as *mut crate::drivers::wm::WmEvent,
            state.edx as usize,
        ),
        crate::syscalls::SYS_WM_MAP_SHARED => sys_wm_map_shared(
            current_slot,
            state.ebx,
            state.ecx as *mut crate::drivers::wm::WmSharedInfo,
        ),
        crate::syscalls::SYS_WM_PRESENT_SHARED => {
            // Shared-surface presentation still composes the client into the LFB
            // and can take several milliseconds for video-sized windows. int 0x80
            // enters with IF=0; leaving IRQs disabled here loses PIT ticks and makes
            // Felix monotonic time run slow in proportion to video resolution.
            //
            // This is safe for the same reason as SYS_WM_FLIP above:
            // timer_may_schedule() refuses task switches while the interrupted
            // context is ring0, so this syscall keeps its kernel continuation and
            // CR3 while timer/device IRQs are allowed to run.
            unsafe {
                asm!("sti");
            }
            let ret = sys_wm_present_shared(
                current_slot,
                state.ebx,
                state.ecx as usize,
                state.edx as *const crate::drivers::wm::WmDirtyRect,
            );
            unsafe {
                asm!("cli");
            }
            ret
        }

        crate::syscalls::SYS_WM_WINDOWS => sys_wm_window_list(
            state.ebx as *mut WindowListItem,
            state.ecx as usize, // max
        ),

        // === PCI ===
        crate::syscalls::SYS_PCI_LIST => {
            sys_pci_list(state.ebx as *mut PciInfoUser, state.ecx as usize)
        }
        crate::syscalls::SYS_FB_INFO => sys_fb_info(state.ebx as *mut FbInfoUser),
        crate::syscalls::SYS_FB_BLIT => sys_fb_blit(state.ebx as *const FbBlit),
        crate::syscalls::SYS_IFCONFIG => sys_ifconfig(
            state.ebx as u32,
            state.ecx as *mut crate::net::stack::IfConfigUser,
        ),

        _ => 0,
    };

    if ret == AUDIO_BLOCK_AND_RESTART {
        return block_and_restart(
            thread_slot,
            esp,
            crate::multitasking::task::WaitReason::Audio,
        );
    }

    if ret == BLOCK_AND_RESTART {
        let reason = match syscall_num {
            crate::syscalls::SYS_READ | crate::syscalls::SYS_WRITE => {
                // read(2)/write(2) are also the normal std::net socket I/O
                // entry points. Keep socket waits on the socket queue rather
                // than labelling them as terminal/pipe input waits.
                let socket_io = unsafe {
                    TASK_MANAGER
                        .tasks
                        .get(current_slot)
                        .and_then(|task| task.as_ref())
                        .and_then(|task| task.fd_table.get(state.ebx as usize))
                        .map_or(false, |desc| matches!(desc, FileDescriptor::Socket { .. }))
                };
                if socket_io {
                    crate::multitasking::task::WaitReason::Socket
                } else {
                    crate::multitasking::task::WaitReason::Input
                }
            }
            crate::syscalls::SYS_POLL => crate::multitasking::task::WaitReason::Poll,
            crate::syscalls::SYS_ACCEPT4
            | crate::syscalls::SYS_CONNECT
            | crate::syscalls::SYS_SENDTO
            | crate::syscalls::SYS_RECVFROM => crate::multitasking::task::WaitReason::Socket,
            _ => crate::multitasking::task::WaitReason::Generic,
        };
        return block_and_restart(thread_slot, esp, reason);
    }

    if syscall_num == crate::syscalls::SYS_CONNECT {
        unsafe {
            if let Some(t) = TASK_MANAGER.tasks[thread_slot].as_mut() {
                t.connect_deadline_ms = 0;
            }
        }
    }

    // println!("ret: 0x{:x}", ret);
    // КЛАДЁМ результат обратно в eax (чтобы пользовательская программа его получила)
    state.eax = ret as u32;

    // A syscall can synchronously stop/kill its own process (kill(getpid(),
    // SIGSTOP), background PTY read -> SIGTTIN, etc.). Never iretd back into a
    // task that the operation just made unrunnable; switch immediately while
    // preserving this syscall frame for a later SIGCONT.
    let must_switch = unsafe {
        thread_slot != 0
            && TASK_MANAGER
                .tasks
                .get(thread_slot)
                .and_then(|t| t.as_ref())
                .map_or(false, |t| {
                    !t.running && (t.stopped || t.zombie || t.thread_exited)
                })
    };
    if must_switch {
        return unsafe { TASK_MANAGER.schedule(esp as *mut CPUState) as u32 };
    }

    if trace_reqwest {
        crate::debugln!(
            "[reqtrace] leave tslot={} n={} ret={:#x} frame={:#x} ueip={:#x} uesp={:#x}",
            thread_slot,
            syscall_num,
            ret,
            esp,
            state.eip,
            state.esp
        );
    }

    // Deliver any signals that arrived during the syscall (e.g. SIGINT while in read/wait).
    // May switch away from this task if the default action is terminate.
    crate::signal::deliver_pending(esp)
}

// ====================== FILE DESCRIPTORS ======================

// open flags (subset of Linux)
const O_RDONLY: usize = 0;
const O_WRONLY: usize = 1;
const O_RDWR: usize = 2;
const O_CREAT: usize = 0x40;
const O_TRUNC: usize = 0x200;
const O_APPEND: usize = 0x400;
const O_DIRECTORY: usize = 0x10000;

const SEEK_SET: u32 = 0;
const SEEK_CUR: u32 = 1;
const SEEK_END: u32 = 2;

// Linux errno (returned as -errno in eax)
const EPERM: usize = (-1isize) as usize;
const ENOENT: usize = (-2isize) as usize;
const ESRCH: usize = (-3isize) as usize;
const ENXIO: usize = (-6isize) as usize;
const EIO: usize = (-5isize) as usize;
const EBADF: usize = (-9isize) as usize;
const EAGAIN: usize = (-11isize) as usize;
const ENOMEM: usize = (-12isize) as usize;
const EFAULT: usize = (-14isize) as usize;
const EBUSY: usize = (-16isize) as usize;
const EDEADLK: usize = (-35isize) as usize;
const EEXIST: usize = (-17isize) as usize;
const EXDEV: usize = (-18isize) as usize;
const EINVAL: usize = (-22isize) as usize;
const ENOTTY: usize = (-25isize) as usize;
const EPIPE: usize = (-32isize) as usize;
const ENOSYS: usize = (-38isize) as usize;
const EOPNOTSUPP: usize = (-95isize) as usize;
const EAFNOSUPPORT: usize = (-97isize) as usize;
const ECONNREFUSED: usize = (-111isize) as usize;
const ETIMEDOUT: usize = (-110isize) as usize;
const EINPROGRESS: usize = (-115isize) as usize;
const BLOCK_AND_RESTART: usize = usize::MAX - 0x1000;
const AUDIO_BLOCK_AND_RESTART: usize = BLOCK_AND_RESTART - 1;

static NEXT_EPHEMERAL_PORT: AtomicU32 = AtomicU32::new(0);

fn alloc_ephemeral_port() -> u16 {
    const FIRST: u32 = 49_152;
    const COUNT: u32 = 65_536 - FIRST;
    (FIRST + NEXT_EPHEMERAL_PORT.fetch_add(1, Ordering::Relaxed) % COUNT) as u16
}
const ENOTDIR: usize = (-20isize) as usize;

const S_IFREG: u32 = 0o100000;
const S_IFDIR: u32 = 0o040000;
const S_IFCHR: u32 = 0o020000;
const S_IFBLK: u32 = 0o060000;

/// Linux i386 getrandom(2). Felix currently has one entropy pool, so
/// GRND_RANDOM/GRND_NONBLOCK do not select a different source; the flag bits
/// are accepted for ABI compatibility.
pub fn sys_getrandom(buf: *mut u8, len: usize, flags: u32) -> usize {
    const GRND_NONBLOCK: u32 = 0x0001;
    const GRND_RANDOM: u32 = 0x0002;

    if flags & !(GRND_NONBLOCK | GRND_RANDOM) != 0 {
        return EINVAL;
    }
    if len == 0 {
        return 0;
    }
    if buf.is_null() {
        return EFAULT;
    }

    let out = unsafe { core::slice::from_raw_parts_mut(buf, len) };
    crate::random::fill_bytes(out);
    len
}

/// Linux i386 `struct stat64` (glibc layout).
#[repr(C, packed)]
pub struct Stat64 {
    st_dev: u64,
    __pad0: [u8; 4],
    __st_ino: u32,
    st_mode: u32,
    st_nlink: u32,
    st_uid: u32,
    st_gid: u32,
    st_rdev: u64,
    __pad3: [u8; 4],
    st_size: i64,
    st_blksize: u32,
    st_blocks: u64,
    st_atime: u32,
    st_atime_nsec: u32,
    st_mtime: u32,
    st_mtime_nsec: u32,
    st_ctime: u32,
    st_ctime_nsec: u32,
    st_ino: u64,
}

fn probe_inode_size(inode: u32) -> u64 {
    let mut size = 0u64;
    let mut buf = [0u8; 1024];
    loop {
        let n = VFS.get().read_at(inode, size, &mut buf);
        if n == 0 {
            break;
        }
        size += n as u64;
        if n < buf.len() {
            break;
        }
        // safety cap ~16 MiB
        if size > 16 * 1024 * 1024 {
            break;
        }
    }
    size
}

fn path_is_dir(path: &str) -> bool {
    VFS.get()
        .metadata(path)
        .map_or(false, |m| m.mode & 0o170000 == S_IFDIR)
}

fn fill_stat64(st: &mut Stat64, meta: Metadata) {
    let fs_id = (meta.inode >> 24) as u64;
    *st = Stat64 {
        st_dev: fs_id + 1,
        __pad0: [0; 4],
        __st_ino: meta.inode,
        st_mode: meta.mode,
        st_nlink: meta.nlink.max(1),
        st_uid: meta.uid,
        st_gid: meta.gid,
        st_rdev: meta.rdev,
        __pad3: [0; 4],
        st_size: meta.size as i64,
        st_blksize: meta.blksize.max(1),
        st_blocks: meta.blocks,
        st_atime: meta.atime,
        st_atime_nsec: 0,
        st_mtime: meta.mtime,
        st_mtime_nsec: 0,
        st_ctime: meta.ctime,
        st_ctime_nsec: 0,
        st_ino: meta.inode as u64,
    };
}

fn synthetic_meta(inode: u32, mode: u32) -> Metadata {
    Metadata {
        inode,
        mode,
        nlink: 1,
        blksize: 4096,
        ..Metadata::default()
    }
}

fn normalize_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    if parts.is_empty() {
        return "/".to_string();
    }
    let mut out = String::from("/");
    out.push_str(&parts.join("/"));
    out
}

fn resolve_task_path(current_slot: usize, path: &str) -> String {
    if path.starts_with('/') {
        return normalize_path(path);
    }
    let cwd = unsafe {
        TASK_MANAGER
            .tasks
            .get(current_slot)
            .and_then(|t| t.as_ref())
            .map(|t| t.cwd.clone())
            .unwrap_or_else(|| "/".to_string())
    };
    if cwd == "/" {
        normalize_path(&alloc::format!("/{}", path))
    } else {
        normalize_path(&alloc::format!("{}/{}", cwd, path))
    }
}

fn copy_cstr_from_user(ptr: *const u8) -> alloc::string::String {
    if ptr.is_null() {
        return alloc::string::String::new();
    }
    let mut buf = Vec::with_capacity(64);
    unsafe {
        for i in 0..255 {
            let b = core::ptr::read_volatile(ptr.add(i));
            if b == 0 {
                break;
            }
            buf.push(b);
        }
    }
    alloc::string::String::from_utf8_lossy(&buf).into_owned()
}

pub fn sys_open(current_slot: usize, path_ptr: *const u8, flags: usize, create_mode: u32) -> usize {
    let raw_path = copy_cstr_from_user(path_ptr);
    if raw_path.is_empty() {
        println!("[open] empty path ptr={:p}", path_ptr);
        return ENOENT;
    }
    let path_buf = resolve_task_path(current_slot, &raw_path);
    let path = path_buf.as_str();

    // /dev/tty is process-relative: it reopens the concrete controlling PTY
    // slave rather than dispatching I/O through a global DevFS device object.
    if path == "/dev/tty" {
        let pty_id = unsafe {
            TASK_MANAGER
                .tasks
                .get(current_slot)
                .and_then(|t| t.as_ref())
                .map(|t| t.pty_id)
                .unwrap_or(-1)
        };
        if pty_id < 0 {
            return ENXIO;
        }
        if !crate::tty::add_ref(pty_id as usize, PtySide::Slave) {
            return ENXIO;
        }
        unsafe {
            if let Some(ref mut current) = TASK_MANAGER.tasks[current_slot] {
                if let Some(fd) = current.fd_table.alloc_fd() {
                    if current
                        .fd_table
                        .insert(fd, FileDescriptor::new_pty(pty_id as usize, PtySide::Slave))
                    {
                        let status = (flags as u32) & crate::filesystem::file::O_NONBLOCK;
                        let _ = current.fd_table.set_flags(fd, status);
                        return fd;
                    }
                }
            }
        }
        crate::tty::close_ref(pty_id as usize, PtySide::Slave);
        return ENOMEM;
    }

    // Directory open (explicit or path is a dir)
    if path_is_dir(path) {
        if flags & O_WRONLY != 0 || flags & O_RDWR != 0 {
            return EINVAL;
        }
        let pb = path.as_bytes();
        if pb.len() >= 96 {
            return ENAMETOOLONG_OR_EINVAL();
        }
        let mut path_buf = [0u8; 96];
        path_buf[..pb.len()].copy_from_slice(pb);
        unsafe {
            if let Some(ref mut current) = TASK_MANAGER.tasks[current_slot] {
                if let Some(fd) = current.fd_table.alloc_fd() {
                    current.fd_table.insert(
                        fd,
                        FileDescriptor::Dir {
                            path: path_buf,
                            path_len: pb.len() as u8,
                            cookie: 0,
                        },
                    );
                    let _ = current
                        .fd_table
                        .set_flags(fd, (flags as u32) & crate::filesystem::file::O_NONBLOCK);
                    return fd;
                }
            }
        }
        return EMFILE_OR_ENOMEM();
    }

    if flags & O_DIRECTORY != 0 {
        return ENOTDIR;
    }

    let acc = flags & 3;
    let mode = match acc {
        O_WRONLY => FileMode::WriteOnly,
        O_RDWR => FileMode::ReadWrite,
        _ => FileMode::ReadOnly,
    };

    let mut inode = VFS.get().resolve_path(path);
    let mut created = false;

    if inode.is_none() {
        if flags & O_CREAT != 0 {
            if !VFS.get().create_file(path, &[]) {
                return ENOENT;
            }
            inode = VFS.get().resolve_path(path);
            created = true;
        }
    } else if flags & O_TRUNC != 0 && (acc == O_WRONLY || acc == O_RDWR) {
        let _ = VFS.get().create_file(path, &[]);
        inode = VFS.get().resolve_path(path);
    }

    let Some(inode) = inode else {
        return ENOENT;
    };
    if created {
        let mask = unsafe { TASK_MANAGER.tasks[current_slot].as_ref().map_or(0o022, |t| t.file_umask) };
        if !VFS.get().chmod_inode(inode, create_mode & !mask & 0o7777) { return EIO; }
    }

    if path.starts_with("/dev/input/") {
        let node = crate::drivers::input::node(inode);
        let pid = unsafe { TASK_MANAGER.tasks[current_slot].as_ref().map_or(0, |t| t.pid) };
        if node != 0 && !crate::drivers::input::allowed(pid, node) { return EPERM; }
    }
    let offset = if flags & O_APPEND != 0 {
        VFS.get()
            .metadata_inode(inode)
            .map(|m| m.size)
            .unwrap_or_else(|| probe_inode_size(inode))
    } else {
        0
    };
    // Mounted filesystems also have a non-zero encoded fs_id. Only the /dev
    // namespace is a device descriptor; /proc and /mnt files are normal files.
    let device_kind = if let Some(name) = path.strip_prefix("/dev/") {
        crate::filesystem::devfs::DevFS::device_kind(name)
    } else {
        None
    };

    unsafe {
        if let Some(ref mut current) = TASK_MANAGER.tasks[current_slot] {
            if let Some(fd) = current.fd_table.alloc_fd() {
                let desc = if let Some(kind) = device_kind {
                    FileDescriptor::Device {
                        inode,
                        offset,
                        mode,
                        kind,
                    }
                } else {
                    FileDescriptor::File {
                        inode,
                        offset,
                        mode,
                    }
                };
                if current.fd_table.insert(fd, desc) {
                    let status = (flags as u32) & crate::filesystem::file::OFD_STATUS_MASK;
                    let _ = current.fd_table.set_flags(fd, status);
                    return fd;
                }
                return ENOMEM;
            }
        }
    }
    ENOMEM
}

fn ENAMETOOLONG_OR_EINVAL() -> usize {
    EINVAL
}
fn EMFILE_OR_ENOMEM() -> usize {
    ENOMEM
}

pub fn sys_lseek(current_slot: usize, fd: usize, offset: i32, whence: u32) -> usize {
    unsafe {
        if let Some(ref current) = TASK_MANAGER.tasks[current_slot] {
            match current.fd_table.get(fd).copied() {
                Some(FileDescriptor::File { inode, .. })
                | Some(FileDescriptor::Device { inode, .. }) => {
                    let size = VFS
                        .get()
                        .metadata_inode(inode)
                        .map(|m| m.size)
                        .unwrap_or_else(|| probe_inode_size(inode));
                    let current_off = current.fd_table.get_offset(fd).unwrap_or(0);
                    let base = match whence {
                        SEEK_SET => 0i64,
                        SEEK_CUR => current_off as i64,
                        SEEK_END => size as i64,
                        _ => return EINVAL,
                    };
                    let new = base + offset as i64;
                    if new < 0 {
                        return EINVAL;
                    }
                    let new = new as u64;
                    if !current.fd_table.set_offset(fd, new) {
                        return EBADF;
                    }
                    return new as usize;
                }
                Some(FileDescriptor::Dir { .. }) => {
                    if whence != SEEK_SET || offset != 0 {
                        return EINVAL;
                    }
                    return if current.fd_table.set_cookie(fd, 0) {
                        0
                    } else {
                        EBADF
                    };
                }
                _ => return EBADF,
            }
        }
    }
    EBADF
}

pub fn sys_brk(current_slot: usize, addr: u32) -> usize {
    unsafe {
        if current_slot == 0 || current_slot >= MAX_TASKS as usize {
            return 0;
        }
        let Some(ref mut task) = TASK_MANAGER.tasks[current_slot] else {
            return 0;
        };
        let heap_base = USER_HEAP_BASE;
        if task.heap_next < heap_base {
            task.heap_next = heap_base;
        }
        // brk(0) → current break
        if addr == 0 {
            return task.heap_next as usize;
        }
        if addr < heap_base {
            return task.heap_next as usize;
        }
        // Cap growth: 32 MiB per process
        if addr.saturating_sub(heap_base) > 32 * 1024 * 1024 {
            return task.heap_next as usize;
        }
        let page_size = PAGE_SIZE as u32;
        if addr > task.heap_next {
            let start_page = task.heap_next & !(page_size - 1);
            let end_page = (addr + page_size - 1) & !(page_size - 1);
            let mut p = start_page;
            while p < end_page {
                let need = task.page_refcounts.inc(p);
                if need {
                    task.pd_mut().alloc_and_map_user_page(p);
                }
                p += page_size;
            }
        }
        task.heap_next = addr;
        task.heap_next as usize
    }
}

const MAP_SHARED: u32 = 0x01;
const MAP_PRIVATE: u32 = 0x02;
const MAP_FIXED: u32 = 0x10;
const MAP_ANONYMOUS: u32 = 0x20;
static MUNMAP_TLB_FAILURES: AtomicU32 = AtomicU32::new(0);

/// Linux i386 old mmap arg block (syscall 90).
#[repr(C)]
pub struct MmapArgStruct {
    addr: u32,
    len: u32,
    prot: u32,
    flags: u32,
    fd: i32,
    offset: u32, // byte offset
}

pub fn sys_mmap_old(current_slot: usize, argp: *const MmapArgStruct) -> usize {
    if argp.is_null() {
        return EFAULT;
    }
    let a = unsafe { &*argp };
    // offset is in bytes; mmap2 wants page offset
    let pgoff = a.offset >> 12;
    sys_mmap2(
        current_slot,
        a.addr,
        a.len as usize,
        a.prot,
        a.flags,
        a.fd,
        pgoff,
    )
}

/// mmap2: offset is in pages (4 KiB).
pub fn sys_mmap2(
    current_slot: usize,
    addr: u32,
    len: usize,
    prot: u32,
    flags: u32,
    fd: i32,
    pgoff: u32,
) -> usize {
    if len == 0 {
        return EINVAL;
    }
    if prot & !0x7 != 0 || prot == 0 {
        return EOPNOTSUPP;
    }
    // Cap single mapping at 64 MiB
    if len > 64 * 1024 * 1024 {
        return ENOMEM;
    }
    let page_size = PAGE_SIZE as u32;
    let len_u = ((len as u32) + page_size - 1) & !(page_size - 1);

    let anonymous = flags & MAP_ANONYMOUS != 0 || fd < 0;
    let shared = flags & MAP_SHARED != 0;
    let private = flags & MAP_PRIVATE != 0;
    if shared == private {
        return EINVAL;
    }
    if shared && anonymous {
        // Felix has no fork()/named anonymous-shm object yet, so there is no
        // second process that could attach to an anonymous mapping. Never
        // pretend such a mapping is shared.
        return EOPNOTSUPP;
    }

    unsafe {
        if current_slot == 0 || current_slot >= MAX_TASKS as usize {
            return ENOMEM;
        }
        let Some(ref mut task) = TASK_MANAGER.tasks[current_slot] else {
            return ENOMEM;
        };

        // Pick VA
        let mut va = if flags & MAP_FIXED != 0 {
            if addr == 0 {
                return EINVAL;
            }
            addr & !(page_size - 1)
        } else if addr != 0 {
            // Hint — we honour it if non-zero and not FIXED (simple)
            addr & !(page_size - 1)
        } else {
            // First-fit reuse of page-aligned holes returned by munmap. The
            // userspace runtime maps and releases heap arenas. A pure bump VA
            // allocator would exhaust address space in long-running workloads
            // even after physical pages are recycled.
            let mut reused = None;
            for i in 0..task.mmap_free.len() {
                let (hole_start, hole_len) = task.mmap_free[i];
                if hole_len < len_u {
                    continue;
                }
                reused = Some(hole_start);
                if hole_len == len_u {
                    task.mmap_free.swap_remove(i);
                } else {
                    task.mmap_free[i] = (hole_start + len_u, hole_len - len_u);
                }
                break;
            }

            if let Some(v) = reused {
                v
            } else {
                if task.mmap_next < 0x6000_0000 {
                    task.mmap_next = 0x6000_0000;
                }
                // Keep below the window-manager shared-surface VA range.
                if task.mmap_next.saturating_add(len_u) >= crate::drivers::wm::WM_SHARED_BASE {
                    return ENOMEM;
                }
                let v = task.mmap_next;
                task.mmap_next = task.mmap_next.saturating_add(len_u);
                v
            }
        };

        // Keep ordinary mmap out of the WM-owned shared-surface VA range.
        if va >= crate::drivers::wm::WM_SHARED_BASE
            || va.saturating_add(len_u) > crate::drivers::wm::WM_SHARED_BASE
        {
            return EINVAL;
        }

        let inode = if !anonymous {
            match task.fd_table.get(fd as usize) {
                Some(FileDescriptor::File { inode, .. })
                | Some(FileDescriptor::Device { inode, .. }) => *inode,
                _ => return EBADF,
            }
        } else {
            0
        };

        let end = va + len_u;
        if shared {
            let file_off = (pgoff as u64) * (PAGE_SIZE as u64);
            let Some(meta) = VFS.get().metadata_inode(inode) else {
                return EBADF;
            };
            let last_page_off = file_off.saturating_add(len_u as u64 - PAGE_SIZE as u64);
            if last_page_off >= meta.size {
                // Felix cannot represent POSIX SIGBUS-on-access semantics yet.
                // Reject pages wholly beyond EOF instead of mapping fake zeros.
                return EINVAL;
            }

            // Shared mappings must never silently overlay an unrelated PTE.
            let mut p = va;
            while p < end {
                if task.pd().translate(p).is_some() {
                    return EBUSY;
                }
                p += page_size;
            }

            let mut p = va;
            let mut off = file_off;
            while p < end {
                let frame = match crate::memory::shared::acquire_file_page(inode, off) {
                    Ok(frame) => frame,
                    Err(_) => {
                        // Roll back pages already installed in this mapping.
                        let mut q = va;
                        while q < p {
                            if let Some(phys) = task.pd().translate(q) {
                                task.pd_mut().unmap(q);
                                let frame = phys >> 12;
                                use crate::memory::shared::SharedFrameRelease;
                                match crate::memory::shared::release_shared_frame(frame) {
                                    SharedFrameRelease::NotShared | SharedFrameRelease::Last => {
                                        PAGING.lock().free_phys_frame(frame);
                                    }
                                    SharedFrameRelease::Retained => {}
                                }
                                let _ = task.page_refcounts.dec(q);
                            }
                            q += page_size;
                        }
                        return ENOMEM;
                    }
                };
                let _ = task.page_refcounts.inc(p);
                let mut alloc_pt = || PAGING.lock().alloc_frame();
                task.pd_mut().map(
                    p >> 12,
                    frame,
                    PTEFlags::new().present().writable().user().dirty(),
                    &mut alloc_pt,
                );
                if prot & 0x2 == 0 {
                    task.pd_mut().set_user_page_writable(p, false);
                }
                p += page_size;
                off += PAGE_SIZE as u64;
            }
            return va as usize;
        }

        // MAP_PRIVATE / anonymous mappings get private zero-filled frames.
        let mut p = va;
        while p < end {
            let need = task.page_refcounts.inc(p);
            if need || task.pd().translate(p).is_none() {
                task.pd_mut().alloc_and_map_user_page(p);
            }
            core::ptr::write_bytes(p as *mut u8, 0, PAGE_SIZE);
            p += page_size;
        }

        // File-backed MAP_PRIVATE: copy file contents into the private pages.
        if !anonymous {
            let file_off = (pgoff as u64) * (PAGE_SIZE as u64);
            let mut remaining = len;
            let mut dst = va as *mut u8;
            let mut off = file_off;
            while remaining > 0 {
                let chunk = remaining.min(4096);
                let mut buf = alloc::vec![0u8; chunk];
                let n = VFS.get().read_at(inode, off, &mut buf);
                if n == 0 {
                    break;
                }
                core::ptr::copy_nonoverlapping(buf.as_ptr(), dst, n);
                remaining -= n;
                off += n as u64;
                dst = dst.add(n);
            }
        }

        if prot & 0x2 == 0 {
            let mut p = va;
            while p < end {
                task.pd_mut().set_user_page_writable(p, false);
                p += page_size;
            }
        }

        va as usize
    }
}

pub fn sys_mprotect(current_slot: usize, addr: u32, len: usize, prot: u32) -> usize {
    if len == 0 || addr & (PAGE_SIZE as u32 - 1) != 0 || prot & !0x7 != 0 {
        return EINVAL;
    }
    // x86 without NX can enforce read-only versus writable. PROT_NONE cannot
    // be represented safely yet, so reject it instead of silently granting access.
    if prot == 0 {
        return EOPNOTSUPP;
    }
    let page_size = PAGE_SIZE as u32;
    let Some(end) = addr.checked_add((len as u32).saturating_add(page_size - 1) & !(page_size - 1)) else {
        return EINVAL;
    };
    if end > KERNEL_MMIO_BASE || addr >= end {
        return EINVAL;
    }
    unsafe {
        let Some(task) = TASK_MANAGER.tasks.get_mut(current_slot).and_then(Option::as_mut) else {
            return ESRCH;
        };
        let mut page=addr;
        while page<end {
            if task.pd().translate(page).is_none(){return ENOMEM;}
            page+=page_size;
        }
        page=addr;
        while page<end {
            task.pd_mut().set_user_page_writable(page,prot&0x2!=0);
            let _=crate::smp::shootdown_tlb(task.page_dir_phys,page);
            page+=page_size;
        }
    }
    0
}

pub fn sys_msync(current_slot: usize, addr: u32, len: usize, flags: u32) -> usize {
    const MS_ASYNC:u32=1;const MS_INVALIDATE:u32=2;const MS_SYNC:u32=4;
    if len==0 || addr&(PAGE_SIZE as u32-1)!=0 || flags&!(MS_ASYNC|MS_INVALIDATE|MS_SYNC)!=0 || flags&(MS_ASYNC|MS_SYNC)==0 || flags&(MS_ASYNC|MS_SYNC)==(MS_ASYNC|MS_SYNC){return EINVAL;}
    let page_size=PAGE_SIZE as u32;
    let Some(end)=addr.checked_add((len as u32).saturating_add(page_size-1)&!(page_size-1)) else{return EINVAL;};
    unsafe {
        let Some(task)=TASK_MANAGER.tasks.get(current_slot).and_then(Option::as_ref) else{return ESRCH;};
        let mut page=addr;
        while page<end {
            let Some(phys)=task.pd().translate(page) else{return ENOMEM;};
            if flags&MS_SYNC!=0 {crate::memory::shared::sync_shared_frame(phys>>12);}
            page+=page_size;
        }
    }
    0
}

pub fn sys_munmap(current_slot: usize, addr: u32, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let page_size = PAGE_SIZE as u32;
    let start = addr & !(page_size - 1);
    let end = (addr.saturating_add(len as u32) + page_size - 1) & !(page_size - 1);
    if start >= crate::drivers::wm::WM_SHARED_BASE || end > crate::drivers::wm::WM_SHARED_BASE {
        return EINVAL;
    }
    unsafe {
        if let Some(ref mut task) = TASK_MANAGER.tasks[current_slot] {
            let mut p = start;
            let mut remotely_flushed = true;
            while p < end && p < KERNEL_MMIO_BASE {
                let should = task.page_refcounts.dec(p);
                if should {
                    // Capture the physical frame before clearing the PTE. The
                    // old implementation unmapped the VA but leaked the frame
                    // forever, which makes allocation-heavy runtimes such as
                    // Tokio exhaust all RAM after enough mmap/munmap churn.
                    let frame = task.pd().translate(p).map(|phys| phys >> 12);
                    task.pd_mut().unmap(p);
                    let flushed = crate::smp::shootdown_tlb(task.page_dir_phys, p);
                    remotely_flushed &= flushed;
                    if flushed {
                        if let Some(frame) = frame {
                            crate::memory::shared::release_user_frame(frame);
                        }
                    } else {
                        let failures = MUNMAP_TLB_FAILURES
                            .fetch_add(1, Ordering::Relaxed)
                            .saturating_add(1);
                        if failures <= 4 || failures.is_power_of_two() {
                            crate::debugln!(
                                "[vm] munmap TLB shootdown failed count={} pd={:#x} va={:#x}; retaining frame",
                                failures,
                                task.page_dir_phys,
                                p
                            );
                        }
                    }
                }
                p += page_size;
            }

            // Recycle the virtual range as well. Only the auto-mmap arena is
            // eligible; stack/ELF/fixed mappings must never become allocator
            // holes. If a page is still referenced, keep the whole range out of
            // the free list rather than risk overlapping a live mapping.
            if remotely_flushed
                && start >= 0x6000_0000
                && end <= crate::drivers::wm::WM_SHARED_BASE
                && end > start
            {
                let mut q = start;
                let mut fully_unmapped = true;
                while q < end {
                    if task.pd().translate(q).is_some() {
                        fully_unmapped = false;
                        break;
                    }
                    q += page_size;
                }
                if fully_unmapped {
                    task.mmap_free.push((start, end - start));
                    task.mmap_free.sort_unstable_by_key(|entry| entry.0);

                    let mut i = 0usize;
                    while i + 1 < task.mmap_free.len() {
                        let (a_start, a_len) = task.mmap_free[i];
                        let (b_start, b_len) = task.mmap_free[i + 1];
                        let a_end = a_start.saturating_add(a_len);
                        if a_end >= b_start {
                            let merged_end = a_end.max(b_start.saturating_add(b_len));
                            task.mmap_free[i] = (a_start, merged_end - a_start);
                            task.mmap_free.remove(i + 1);
                        } else {
                            i += 1;
                        }
                    }
                }
            }
            return 0;
        }
    }
    EINVAL
}

const TCGETS: u32 = 0x5401;
const TCSETS: u32 = 0x5402;
const TCSETSW: u32 = 0x5403;
const TCSETSF: u32 = 0x5404;
const TIOCGPGRP: u32 = 0x540F;
const TIOCSPGRP: u32 = 0x5410;
const TIOCGWINSZ: u32 = 0x5413;
const TIOCSWINSZ: u32 = 0x5414;
const IFLAG_ICRNL: u32 = 0x0100;
const OFLAG_OPOST: u32 = 0x0001;
const OFLAG_ONLCR: u32 = 0x0004;
const LFLAG_ISIG: u32 = 0x0001;
const LFLAG_ICANON: u32 = 0x0002;
const LFLAG_ECHO: u32 = 0x0008;
const LFLAG_TOSTOP: u32 = 0x0100;

#[repr(C)]
#[derive(Clone, Copy)]
struct TermiosUser {
    c_iflag: u32,
    c_oflag: u32,
    c_cflag: u32,
    c_lflag: u32,
    c_line: u8,
    c_cc: [u8; 19],
}

pub fn sys_ioctl(current_slot: usize, fd: usize, req: u32, arg: u32) -> usize {
    let desc = unsafe {
        TASK_MANAGER
            .tasks
            .get(current_slot)
            .and_then(|t| t.as_ref())
            .and_then(|t| t.fd_table.get(fd))
            .copied()
    };
    let Some(FileDescriptor::Pty { pty_id, .. }) = desc else {
        return ENOTTY;
    };

    if req == TIOCGPGRP {
        if arg == 0 {
            return EFAULT;
        }
        let Some(pgid) = crate::tty::foreground_pty(pty_id) else {
            return ENOTTY;
        };
        unsafe {
            *(arg as *mut i32) = pgid;
        }
        return 0;
    }
    if req == TIOCSPGRP {
        if arg == 0 {
            return EFAULT;
        }
        let pgid = unsafe { *(arg as *const i32) };
        return if crate::tty::set_foreground_pty(current_slot, pty_id, pgid) {
            0
        } else {
            EPERM
        };
    }
    if req == TIOCGWINSZ {
        if arg == 0 {
            return EFAULT;
        }
        let Some(winsize) = crate::tty::winsize(pty_id) else {
            return ENOTTY;
        };
        unsafe {
            *(arg as *mut crate::tty::WinSize) = winsize;
        }
        return 0;
    }
    if req == TIOCSWINSZ {
        if arg == 0 {
            return EFAULT;
        }
        let winsize = unsafe { *(arg as *const crate::tty::WinSize) };
        return if crate::tty::set_winsize(pty_id, winsize) {
            0
        } else {
            ENOTTY
        };
    }
    match req {
        TCGETS => {
            if arg == 0 {
                return EFAULT;
            }
            let Some(term) = crate::tty::termios(pty_id) else {
                return ENOTTY;
            };
            let mut lflag = 0u32;
            if term.isig {
                lflag |= LFLAG_ISIG;
            }
            if term.canonical {
                lflag |= LFLAG_ICANON;
            }
            if term.echo {
                lflag |= LFLAG_ECHO;
            }
            if term.tostop {
                lflag |= LFLAG_TOSTOP;
            }
            unsafe {
                *(arg as *mut TermiosUser) = TermiosUser {
                    c_iflag: if term.icrnl { IFLAG_ICRNL } else { 0 },
                    c_oflag: (if term.opost { OFLAG_OPOST } else { 0 })
                        | (if term.onlcr { OFLAG_ONLCR } else { 0 }),
                    c_cflag: 0,
                    c_lflag: lflag,
                    c_line: 0,
                    c_cc: term.cc,
                };
            }
            0
        }
        TCSETS | TCSETSW | TCSETSF => {
            if arg == 0 {
                return EFAULT;
            }
            let term = unsafe { *(arg as *const TermiosUser) };
            let state = crate::tty::TermiosState {
                canonical: term.c_lflag & LFLAG_ICANON != 0,
                echo: term.c_lflag & LFLAG_ECHO != 0,
                isig: term.c_lflag & LFLAG_ISIG != 0,
                tostop: term.c_lflag & LFLAG_TOSTOP != 0,
                icrnl: term.c_iflag & IFLAG_ICRNL != 0,
                opost: term.c_oflag & OFLAG_OPOST != 0,
                onlcr: term.c_oflag & OFLAG_ONLCR != 0,
                cc: term.c_cc,
            };
            if !crate::tty::set_termios(pty_id, state) {
                return ENOTTY;
            }
            if req == TCSETSF {
                let _ = crate::tty::flush_input(pty_id);
            }
            // TCSETSW is equivalent to TCSETS for now because Felix does not
            // keep a hardware TX FIFO behind the PTY output queue.
            0
        }
        _ => ENOTTY,
    }
}

pub fn sys_fstat64(current_slot: usize, fd: usize, st_ptr: *mut Stat64) -> usize {
    if st_ptr.is_null() {
        return EFAULT;
    }
    unsafe {
        if let Some(ref current) = TASK_MANAGER.tasks[current_slot] {
            let desc = current.fd_table.get(fd).copied().or_else(|| {
                if fd == 0 {
                    Some(FileDescriptor::ConsoleIn)
                } else if fd == 1 || fd == 2 {
                    Some(FileDescriptor::ConsoleOut)
                } else {
                    None
                }
            });
            let meta = match desc {
                Some(FileDescriptor::File { inode, .. })
                | Some(FileDescriptor::Device { inode, .. }) => VFS
                    .get()
                    .metadata_inode(inode)
                    .unwrap_or_else(|| synthetic_meta(inode, S_IFREG | 0o644)),
                Some(FileDescriptor::Dir { path, path_len, .. }) => {
                    let path = core::str::from_utf8(&path[..path_len as usize]).unwrap_or("/");
                    VFS.get()
                        .metadata(path)
                        .unwrap_or_else(|| synthetic_meta(1, S_IFDIR | 0o755))
                }
                Some(FileDescriptor::ConsoleIn)
                | Some(FileDescriptor::ConsoleOut)
                | Some(FileDescriptor::Pty { .. }) => synthetic_meta(0, S_IFCHR | 0o620),
                Some(FileDescriptor::Pipe { pipe_id, .. }) => {
                    synthetic_meta(pipe_id as u32, 0o010600)
                }
                Some(FileDescriptor::UnixSocket { read_pipe, .. }) => {
                    synthetic_meta(read_pipe as u32, 0o140600)
                }
                Some(FileDescriptor::Socket { socket_id }) => {
                    synthetic_meta(socket_id as u32, 0o140600)
                }
                None => return EBADF,
            };
            fill_stat64(&mut *st_ptr, meta);
            return 0;
        }
    }
    EBADF
}

pub fn sys_stat64(current_slot: usize, path_ptr: *const u8, st_ptr: *mut Stat64) -> usize {
    if st_ptr.is_null() || path_ptr.is_null() {
        return EFAULT;
    }
    let raw = copy_cstr_from_user(path_ptr);
    if raw.is_empty() {
        return ENOENT;
    }
    let path = resolve_task_path(current_slot, &raw);
    if path == "/dev/tty" {
        let has_tty = unsafe {
            TASK_MANAGER
                .tasks
                .get(current_slot)
                .and_then(|t| t.as_ref())
                .map_or(false, |t| t.pty_id >= 0)
        };
        if !has_tty {
            return ENXIO;
        }
        unsafe {
            fill_stat64(&mut *st_ptr, synthetic_meta(0, S_IFCHR | 0o620));
        }
        return 0;
    }
    let Some(meta) = VFS.get().metadata(&path) else {
        return ENOENT;
    };
    unsafe {
        fill_stat64(&mut *st_ptr, meta);
    }
    0
}

pub fn sys_getdents64(current_slot: usize, fd: usize, dirp: *mut u8, count: usize) -> usize {
    if dirp.is_null() || count < 24 {
        return EINVAL;
    }
    unsafe {
        let Some(ref mut current) = TASK_MANAGER.tasks[current_slot] else {
            return EBADF;
        };
        let path_str = match current.fd_table.get(fd) {
            Some(FileDescriptor::Dir { path, path_len, .. }) => {
                core::str::from_utf8(&path[..*path_len as usize]).unwrap_or("/")
            }
            _ => return ENOTDIR,
        };
        let cookie = current.fd_table.get_cookie(fd).unwrap_or(0);
        let entries = match VFS.get().list_directory_entries(path_str) {
            Some(e) => e,
            None => return ENOTDIR,
        };
        let mut written = 0usize;
        let mut idx = cookie as usize;
        while idx < entries.len() {
            let e = &entries[idx];
            let name = e.name.as_bytes();
            // reclen = 19 + name + NUL, aligned to 8
            let base = 19 + name.len() + 1;
            let reclen = (base + 7) & !7;
            if written + reclen > count {
                break;
            }
            let p = dirp.add(written);
            // d_ino u64
            core::ptr::write_unaligned(p as *mut u64, e.inode as u64);
            // d_off i64 = next index
            core::ptr::write_unaligned(p.add(8) as *mut i64, (idx + 1) as i64);
            // d_reclen u16
            core::ptr::write_unaligned(p.add(16) as *mut u16, reclen as u16);
            // d_type u8: DT_DIR=4, DT_REG=8
            *p.add(18) = if e.file_type == 2 { 4 } else { 8 };
            // d_name
            core::ptr::copy_nonoverlapping(name.as_ptr(), p.add(19), name.len());
            *p.add(19 + name.len()) = 0;
            written += reclen;
            idx += 1;
        }
        let _ = current.fd_table.set_cookie(fd, idx as u32);
        written
    }
}

pub fn sys_read(current_slot: usize, fd: usize, buf_ptr: *mut u8, count: usize) -> usize {
    unsafe {
        if let Some(ref mut current) = TASK_MANAGER.tasks[current_slot] {
            // Fallback: bare fd 0 with empty table still means console
            let desc = current.fd_table.get(fd).copied().or_else(|| {
                if fd == 0 {
                    Some(FileDescriptor::ConsoleIn)
                } else {
                    None
                }
            });

            match desc {
                Some(FileDescriptor::ConsoleIn) => {
                    return sys_read_stdin(buf_ptr, count);
                }
                Some(FileDescriptor::File { inode, mode, .. }) => {
                    if mode == FileMode::WriteOnly {
                        return 0;
                    }
                    let offset = current.fd_table.get_offset(fd).unwrap_or(0);
                    let mut temp = alloc::vec![0u8; count];
                    let bytes = VFS.get().read_at(inode, offset, &mut temp);
                    if bytes > 0 {
                        core::ptr::copy_nonoverlapping(temp.as_ptr(), buf_ptr, bytes);
                        let _ = current.fd_table.advance_offset(fd, bytes as u64);
                    }
                    return bytes;
                }
                Some(FileDescriptor::Pipe { pipe_id, end }) => {
                    if end != PipeEnd::Read {
                        return 0;
                    }
                    if current.fd_table.is_nonblock(fd) {
                        return pipe::pipe_try_read(pipe_id, buf_ptr, count);
                    }
                    let result = pipe::pipe_try_read(pipe_id, buf_ptr, count);
                    return if result == usize::MAX {
                        BLOCK_AND_RESTART
                    } else {
                        result
                    };
                }
                Some(FileDescriptor::UnixSocket { read_pipe, .. }) => {
                    let result = pipe::pipe_try_read(read_pipe, buf_ptr, count);
                    return if result == usize::MAX {
                        if current.fd_table.is_nonblock(fd) { EAGAIN } else { BLOCK_AND_RESTART }
                    } else { result };
                }
                Some(FileDescriptor::Pty { pty_id, side }) => {
                    let nonblock = current.fd_table.is_nonblock(fd);
                    let out = core::slice::from_raw_parts_mut(buf_ptr, count);
                    let result = crate::tty::read(current_slot, pty_id, side, out, nonblock);
                    return if result == crate::tty::WOULD_BLOCK {
                        if nonblock {
                            usize::MAX
                        } else {
                            BLOCK_AND_RESTART
                        }
                    } else {
                        result
                    };
                }
                Some(FileDescriptor::Socket { .. }) => {
                    // Rust std::net::TcpStream uses read(2), not recvfrom(2).
                    // Returning 0 here reports EOF to userspace, which makes
                    // TLS tear down a perfectly live TCP connection.
                    return sys_recvfrom(current_slot, fd, buf_ptr, count);
                }
                Some(FileDescriptor::ConsoleOut) => return 0,
                None => return 0,
                Some(FileDescriptor::Device { inode, mode, .. }) => {
                    if mode == FileMode::WriteOnly {
                        return 0;
                    }
                    let node = crate::drivers::input::node(inode);
                    if node != 0 {
                        let out = core::slice::from_raw_parts_mut(buf_ptr, count);
                        let result = crate::drivers::input::read(current.pid, node, out);
                        return if result == crate::drivers::input::AGAIN && !current.fd_table.is_nonblock(fd) { BLOCK_AND_RESTART } else { result };
                    }
                    let offset = current.fd_table.get_offset(fd).unwrap_or(0);
                    let mut temp = alloc::vec![0u8; count];
                    let bytes = VFS.get().read_at(inode, offset, &mut temp);
                    if bytes > 0 {
                        core::ptr::copy_nonoverlapping(temp.as_ptr(), buf_ptr, bytes);
                        let _ = current.fd_table.advance_offset(fd, bytes as u64);
                    }
                    return bytes;
                }
                _ => {}
            }
        }
    }
    0
}

/// Блокирующее чтение из stdin (буфер клавиатуры).
///
/// Если буфер пуст, задача переходит в состояние ожидания, а планировщик
/// запускает другую задачу. После пробуждения системный вызов повторяется.
pub fn sys_read_stdin(buf_ptr: *mut u8, count: usize) -> usize {
    let mut read = 0;

    while read < count {
        let byte = {
            // KMutex сохраняет и восстанавливает состояние прерываний этого CPU.
            let mut guard = KEYBOARD_BUFFER.lock();
            match &mut *guard {
                Some(b) if !b.is_empty() => Some(b.pop()),
                _ => None,
            }
        };

        match byte {
            Some(b) => {
                unsafe {
                    *buf_ptr.add(read) = b;
                }
                read += 1;
            }
            None => {
                return if read == 0 { BLOCK_AND_RESTART } else { read };
            }
        }
    }
    read
}

pub fn sys_write(current_slot: usize, fd: usize, buf_ptr: *const u8, count: usize) -> usize {
    if count == 0 {
        return 0;
    }

    let mut kernel_buf = alloc::vec![0u8; count];

    // Адреса пользовательских буферов всегда доступны через PD задачи
    // (таск PD активен во время syscall). Трансляция не нужна.
    unsafe {
        core::ptr::copy_nonoverlapping(buf_ptr, kernel_buf.as_mut_ptr(), count);
    }

    let buf = &kernel_buf[..];

    // println!("KERNEL WRITE: fd={} len={} task={} {:02x?}", fd,  count, current_slot, &buf[0..buf.len().min(32)]);

    unsafe {
        if let Some(ref mut current) = TASK_MANAGER.tasks[current_slot] {
            if current.name.starts_with(b"thread-smoke") || current.name.starts_with(b"tokio-smoke")
            {
                println!(
                    "[stdio-trace] task={} fd={} len={}",
                    current_slot, fd, count
                );
            }
            let desc = current.fd_table.get(fd).copied().or_else(|| {
                if fd == 1 || fd == 2 {
                    Some(FileDescriptor::ConsoleOut)
                } else {
                    None
                }
            });

            match desc {
                Some(FileDescriptor::ConsoleOut) | Some(FileDescriptor::ConsoleIn) => {
                    match core::str::from_utf8(buf) {
                        Ok(v) => {
                            print!("{}", v);
                        }
                        Err(_) => println!("{:02x?}", &buf),
                    }
                    return count;
                }
                Some(FileDescriptor::File { inode, mode, .. }) => {
                    if mode == FileMode::ReadOnly {
                        return 0;
                    }
                    if current.fd_table.get_flags(fd) & crate::filesystem::file::O_APPEND != 0 {
                        let (written, new_eof) = VFS.get().append_write(inode, buf);
                        if written > 0 {
                            let _ = current.fd_table.set_offset(fd, new_eof);
                        }
                        return written;
                    }
                    let offset = current.fd_table.get_offset(fd).unwrap_or(0);
                    let written = VFS.get().write_at(inode, offset, buf);
                    if written > 0 {
                        let _ = current.fd_table.advance_offset(fd, written as u64);
                    }
                    return written;
                }
                Some(FileDescriptor::Pipe { pipe_id, end }) => {
                    if end != PipeEnd::Write {
                        return 0;
                    }
                    if current.fd_table.is_nonblock(fd) {
                        return pipe::pipe_try_write(pipe_id, buf_ptr, count);
                    }
                    let result = pipe::pipe_try_write(pipe_id, buf_ptr, count);
                    return if result == usize::MAX {
                        BLOCK_AND_RESTART
                    } else {
                        result
                    };
                }
                Some(FileDescriptor::UnixSocket { write_pipe, .. }) => {
                    let result = pipe::pipe_try_write(write_pipe, buf_ptr, count);
                    return if result == usize::MAX {
                        if current.fd_table.is_nonblock(fd) { EAGAIN } else { BLOCK_AND_RESTART }
                    } else if result == 0 { EPIPE } else { result };
                }
                Some(FileDescriptor::Pty { pty_id, side }) => {
                    let nonblock = current.fd_table.is_nonblock(fd);
                    let result = crate::tty::write(current_slot, pty_id, side, buf, nonblock);
                    return if result == crate::tty::WOULD_BLOCK {
                        if nonblock {
                            usize::MAX
                        } else {
                            BLOCK_AND_RESTART
                        }
                    } else {
                        result
                    };
                }
                Some(FileDescriptor::Socket { .. }) => {
                    // Rust std::net::TcpStream uses write(2), not sendto(2).
                    // Route it through the same smoltcp path as sendto.
                    return sys_sendto(current_slot, fd, buf_ptr, count);
                }
                Some(FileDescriptor::Device { inode, mode, .. }) => {
                    if mode == FileMode::ReadOnly {
                        return 0;
                    }

                    let node = crate::drivers::input::node(inode);
                    if node != 0 { return crate::drivers::input::write(current.pid, node, buf); }
                    if crate::drivers::audio::is_audio_inode(inode) {
                        let nonblock = current.fd_table.is_nonblock(fd);

                        let owner = if current.pid >= 0 {
                            current.pid as usize
                        } else {
                            0
                        };

                        return match crate::drivers::audio::try_write_stream(owner as i32, buf) {
                            crate::drivers::audio::StreamWrite::Written(written) => written,
                            crate::drivers::audio::StreamWrite::WouldBlock if nonblock => EAGAIN,
                            crate::drivers::audio::StreamWrite::WouldBlock => {
                                AUDIO_BLOCK_AND_RESTART
                            }
                            crate::drivers::audio::StreamWrite::Unavailable => 0,
                        };
                    }
                    // O_APPEND is meaningful for seekable regular files, not raw
                    // character/block devices. Device writes use the shared OFD
                    // offset so dup/dup2 still see one position.
                    let offset = current.fd_table.get_offset(fd).unwrap_or(0);
                    let bytes = VFS.get().write_at(inode, offset, buf);
                    if bytes > 0 {
                        let _ = current.fd_table.advance_offset(fd, bytes as u64);
                    }
                    return bytes;
                }
                None => {
                    // legacy: fd 1 without table entry
                    if fd == 1 || fd == 2 {
                        match core::str::from_utf8(buf) {
                            Ok(v) => print!("{}", v),
                            Err(_) => {}
                        }
                        return count;
                    }
                    return 0;
                }
                _ => {}
            }
        }
    }
    0
}

fn close_descriptor(closed: ClosedFileDescriptor) {
    if !closed.last_open_ref {
        return;
    }
    match closed.desc {
        FileDescriptor::Socket { socket_id } => {
            // Do not block the calling userspace thread on the global network
            // stack spinlock. In particular, a current-thread Tokio runtime
            // would stop polling every other socket while close() spins here.
            // The smoltcp handle is removed by the next NetStack::poll().
            crate::net::stack::defer_remove_handle(socket_id);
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

pub fn sys_close(current_slot: usize, fd: usize) -> usize {
    unsafe {
        if let Some(ref mut current) = TASK_MANAGER.tasks[current_slot] {
            if let Some(desc) = current.fd_table.close(fd) {
                close_descriptor(desc);
                return 0;
            }
        }
    }
    usize::MAX
}

pub fn sys_ftruncate(current_slot: usize, fd: usize, length: u64) -> usize {
    let inode = unsafe {
        let Some(task)=TASK_MANAGER.tasks.get(current_slot).and_then(Option::as_ref) else{return ESRCH;};
        match task.fd_table.get(fd) {
            Some(FileDescriptor::File{inode,mode:FileMode::WriteOnly|FileMode::ReadWrite,..})=>*inode,
            Some(FileDescriptor::File{..})=>return EINVAL,
            Some(_)=>return EINVAL,
            None=>return EBADF,
        }
    };
    if VFS.get().truncate(inode,length){0}else{EINVAL}
}

pub fn sys_fsync(current_slot: usize, fd: usize) -> usize {
    let inode=unsafe {
        let Some(task)=TASK_MANAGER.tasks.get(current_slot).and_then(Option::as_ref) else{return ESRCH;};
        match task.fd_table.get(fd){Some(FileDescriptor::File{inode,..})=>*inode,Some(_)=>return EINVAL,None=>return EBADF}
    };
    if VFS.get().sync(inode){0}else{EIO}
}

pub fn sys_openpty(current_slot: usize, fds: *mut u32) -> usize {
    if fds.is_null() {
        return EFAULT;
    }
    let Some(pty_id) = crate::tty::alloc_pty(current_slot) else {
        return ENOMEM;
    };
    unsafe {
        let Some(ref mut current) = TASK_MANAGER.tasks[current_slot] else {
            crate::tty::close_ref(pty_id, PtySide::Master);
            crate::tty::close_ref(pty_id, PtySide::Slave);
            return ENOMEM;
        };
        let Some(master_fd) = current.fd_table.alloc_fd() else {
            crate::tty::close_ref(pty_id, PtySide::Master);
            crate::tty::close_ref(pty_id, PtySide::Slave);
            return ENOMEM;
        };
        current
            .fd_table
            .insert(master_fd, FileDescriptor::new_pty(pty_id, PtySide::Master));
        let Some(slave_fd) = current.fd_table.alloc_fd() else {
            let _ = current.fd_table.close(master_fd);
            crate::tty::close_ref(pty_id, PtySide::Master);
            crate::tty::close_ref(pty_id, PtySide::Slave);
            return ENOMEM;
        };
        current
            .fd_table
            .insert(slave_fd, FileDescriptor::new_pty(pty_id, PtySide::Slave));
        *fds = master_fd as u32;
        *fds.add(1) = slave_fd as u32;
    }
    pty_id
}

pub fn sys_pipe(current_slot: usize, pipefd: *mut u32) -> usize {
    let pipe_id = match pipe::pipe_create() {
        Some(id) => id,
        None => return usize::MAX,
    };
    unsafe {
        if let Some(ref mut current) = TASK_MANAGER.tasks[current_slot] {
            let r = match current.fd_table.alloc_fd() {
                Some(f) => f,
                None => {
                    pipe::pipe_close_reader(pipe_id);
                    pipe::pipe_close_writer(pipe_id);
                    return usize::MAX;
                }
            };
            current
                .fd_table
                .insert(r, FileDescriptor::new_pipe(pipe_id, PipeEnd::Read));
            let w = match current.fd_table.alloc_fd() {
                Some(f) => f,
                None => {
                    let _ = current.fd_table.close(r);
                    pipe::pipe_close_reader(pipe_id);
                    pipe::pipe_close_writer(pipe_id);
                    return usize::MAX;
                }
            };
            current
                .fd_table
                .insert(w, FileDescriptor::new_pipe(pipe_id, PipeEnd::Write));
            *pipefd = r as u32;
            *pipefd.add(1) = w as u32;
            return 0;
        }
    }
    usize::MAX
}

pub fn sys_dup2(current_slot: usize, oldfd: usize, newfd: usize) -> usize {
    unsafe {
        if let Some(ref mut current) = TASK_MANAGER.tasks[current_slot] {
            if current.fd_table.get(oldfd).is_none() || newfd >= 64 {
                return usize::MAX;
            }
            if oldfd == newfd {
                return newfd;
            }
            // dup2 shares the same open-file description. Do not increment
            // pipe/PTY backing counts: those belong to the OFD, not each fd.
            if let Some(old) = current.fd_table.close(newfd) {
                close_descriptor(old);
            }
            if current.fd_table.dup2(oldfd, newfd) {
                return newfd;
            }
        }
    }
    usize::MAX
}

// ====================== FILESYSTEM OPERATIONS ======================

pub fn sys_mkdir(current_slot: usize, path_ptr: *const u8, mode: u32) -> usize {
    let raw = copy_cstr_from_user(path_ptr);
    if raw.is_empty() {
        return EINVAL;
    }
    let path = resolve_task_path(current_slot, &raw);
    // POSIX: mkdir на существующем пути — EEXIST, а не общая ошибка.
    // От этого зависит std::fs::create_dir_all в userspace.
    if VFS.get().resolve_path(&path).is_some() { return EEXIST; }
    if !VFS.get().mkdir(&path) { return EIO; }
    let Some(inode)=VFS.get().resolve_path(&path) else{return EIO;};
    let mask=unsafe{TASK_MANAGER.tasks[current_slot].as_ref().map_or(0o022,|t|t.file_umask)};
    if VFS.get().chmod_inode(inode,mode&!mask&0o7777){0}else{EIO}
}

fn fd_inode(current_slot:usize,fd:usize)->Result<u32,usize>{unsafe{TASK_MANAGER.tasks.get(current_slot).and_then(Option::as_ref).and_then(|t|t.fd_table.get(fd)).and_then(|d|match d{FileDescriptor::File{inode,..}|FileDescriptor::Device{inode,..}=>Some(*inode),_=>None}).ok_or(EBADF)}}
pub fn sys_chmod(current_slot:usize,path:*const u8,mode:u32)->usize{if mode&!0o7777!=0{return EINVAL;}let raw=copy_cstr_from_user(path);if raw.is_empty(){return EINVAL;}let path=resolve_task_path(current_slot,&raw);let Some(inode)=VFS.get().resolve_path(&path)else{return ENOENT;};if VFS.get().chmod_inode(inode,mode){0}else{EOPNOTSUPP}}
pub fn sys_fchmod(current_slot:usize,fd:usize,mode:u32)->usize{if mode&!0o7777!=0{return EINVAL;}let Ok(inode)=fd_inode(current_slot,fd)else{return EBADF;};if VFS.get().chmod_inode(inode,mode){0}else{EOPNOTSUPP}}
fn chown_inode(inode:u32,uid:u32,gid:u32)->usize{let Some(meta)=VFS.get().metadata_inode(inode)else{return ENOENT;};let uid=if uid==u32::MAX||uid==u16::MAX as u32{meta.uid}else{uid};let gid=if gid==u32::MAX||gid==u16::MAX as u32{meta.gid}else{gid};if VFS.get().chown_inode(inode,uid,gid){0}else{EOPNOTSUPP}}
pub fn sys_chown(current_slot:usize,path:*const u8,uid:u32,gid:u32)->usize{let raw=copy_cstr_from_user(path);if raw.is_empty(){return EINVAL;}let path=resolve_task_path(current_slot,&raw);let Some(inode)=VFS.get().resolve_path(&path)else{return ENOENT;};chown_inode(inode,uid,gid)}
pub fn sys_fchown(current_slot:usize,fd:usize,uid:u32,gid:u32)->usize{let Ok(inode)=fd_inode(current_slot,fd)else{return EBADF;};chown_inode(inode,uid,gid)}
pub fn sys_umask(current_slot:usize,mask:u32)->usize{unsafe{let Some(task)=TASK_MANAGER.tasks.get_mut(current_slot).and_then(Option::as_mut)else{return ESRCH;};let old=task.file_umask;task.file_umask=mask&0o777;old as usize}}

pub fn sys_rmdir(current_slot: usize, path_ptr: *const u8) -> usize {
    let raw = copy_cstr_from_user(path_ptr);
    if raw.is_empty() {
        return EINVAL;
    }
    let path = resolve_task_path(current_slot, &raw);
    let success = VFS.get().rmdir(&path);
    if success { 0 } else { usize::MAX }
}

pub fn sys_unlink(current_slot: usize, path_ptr: *const u8) -> usize {
    let raw = copy_cstr_from_user(path_ptr);
    if raw.is_empty() {
        return EINVAL;
    }
    let path = resolve_task_path(current_slot, &raw);
    let success = VFS.get().remove_file(&path);
    if success { 0 } else { usize::MAX }
}

pub fn sys_rename(current_slot: usize, old_ptr: *const u8, new_ptr: *const u8) -> usize {
    let old_raw = copy_cstr_from_user(old_ptr);
    let new_raw = copy_cstr_from_user(new_ptr);
    if old_raw.is_empty() || new_raw.is_empty() {
        return EINVAL;
    }
    let old = resolve_task_path(current_slot, &old_raw);
    let new = resolve_task_path(current_slot, &new_raw);
    match VFS.get().rename(&old, &new) {
        Ok(()) => {
            // Regular file descriptors are inode-backed and survive naturally.
            // Directory descriptors still carry a namespace path for getdents,
            // so retarget every open directory fd after a successful rename.
            unsafe {
                for task in TASK_MANAGER.tasks.iter_mut().flatten() {
                    task.fd_table.rewrite_dir_paths(&old, &new);
                }
            }
            0
        }
        Err(RenameError::NotFound) => ENOENT,
        Err(RenameError::Exists) => EEXIST,
        Err(RenameError::CrossDevice) => EXDEV,
        Err(RenameError::Unsupported) => EINVAL,
    }
}

/// Читает содержимое директории и записывает имена файлов
/// (разделённые '\n') в пользовательский буфер.
/// Возвращает количество записанных байт или 0 при ошибке.
pub fn sys_ls(
    current_slot: usize,
    path_ptr: *const u8,
    buf_ptr: *mut u8,
    buf_size: usize,
) -> usize {
    let raw = copy_cstr_from_user(path_ptr);
    let path = if raw.is_empty() {
        unsafe {
            TASK_MANAGER.tasks[current_slot]
                .as_ref()
                .map(|t| t.cwd.clone())
                .unwrap_or_else(|| "/".to_string())
        }
    } else {
        resolve_task_path(current_slot, &raw)
    };

    let entries = match VFS.get().list_directory_entries(&path) {
        Some(e) => e,
        None => return 0,
    };

    let mut pos = 0usize;
    for entry in &entries {
        let name = entry.name.as_bytes();
        let is_dir = entry.file_type == 2;
        let entry_len = name.len() + if is_dir { 1 } else { 0 } + 1;
        if pos + entry_len > buf_size {
            break;
        }
        unsafe {
            core::ptr::copy_nonoverlapping(name.as_ptr(), buf_ptr.add(pos), name.len());
            pos += name.len();
            if is_dir {
                *buf_ptr.add(pos) = b'/';
                pos += 1;
            }
            *buf_ptr.add(pos) = b'\n';
            pos += 1;
        }
    }
    pos
}

pub fn sys_chdir(current_slot: usize, path_ptr: *const u8) -> usize {
    let raw = copy_cstr_from_user(path_ptr);
    if raw.is_empty() {
        return ENOENT;
    }
    let path = resolve_task_path(current_slot, &raw);
    if !path_is_dir(&path) {
        return ENOTDIR;
    }
    unsafe {
        if let Some(ref mut task) = TASK_MANAGER.tasks[current_slot] {
            task.cwd = path;
            return 0;
        }
    }
    EINVAL
}

pub fn sys_getcwd(current_slot: usize, buf: *mut u8, size: usize) -> usize {
    if buf.is_null() || size == 0 {
        return EFAULT;
    }
    let cwd = unsafe {
        TASK_MANAGER
            .tasks
            .get(current_slot)
            .and_then(|t| t.as_ref())
            .map(|t| t.cwd.clone())
            .unwrap_or_else(|| "/".to_string())
    };
    let need = cwd.len() + 1;
    if need > size {
        return ENOMEM;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(cwd.as_ptr(), buf, cwd.len());
        *buf.add(cwd.len()) = 0;
    }
    need
}

pub fn sys_getpid(current_slot: usize) -> usize {
    unsafe {
        TASK_MANAGER.tasks[current_slot]
            .as_ref()
            .map(|t| t.pid as usize)
            .unwrap_or(usize::MAX)
    }
}

pub fn sys_getppid(current_slot: usize) -> usize {
    unsafe {
        TASK_MANAGER.tasks[current_slot]
            .as_ref()
            .map(|t| t.ppid.max(0) as usize)
            .unwrap_or(usize::MAX)
    }
}

pub fn sys_getpgrp(current_slot: usize) -> usize {
    unsafe {
        TASK_MANAGER.tasks[current_slot]
            .as_ref()
            .map(|t| t.pgid as usize)
            .unwrap_or(usize::MAX)
    }
}

fn process_slot_for(current_slot: usize, pid: i32) -> Option<usize> {
    if pid == 0 {
        return Some(current_slot);
    }
    unsafe { TASK_MANAGER.slot_by_pid(pid) }
}

pub fn sys_getpgid(current_slot: usize, pid: i32) -> usize {
    let Some(slot) = process_slot_for(current_slot, pid) else {
        return usize::MAX;
    };
    unsafe {
        TASK_MANAGER.tasks[slot]
            .as_ref()
            .map(|t| t.pgid as usize)
            .unwrap_or(usize::MAX)
    }
}

pub fn sys_getsid(current_slot: usize, pid: i32) -> usize {
    let Some(slot) = process_slot_for(current_slot, pid) else {
        return usize::MAX;
    };
    unsafe {
        TASK_MANAGER.tasks[slot]
            .as_ref()
            .map(|t| t.sid as usize)
            .unwrap_or(usize::MAX)
    }
}

pub fn sys_setpgid(current_slot: usize, pid: i32, pgid: i32) -> usize {
    let caller_pid = unsafe {
        TASK_MANAGER.tasks[current_slot]
            .as_ref()
            .map(|t| t.pid)
            .unwrap_or(-1)
    };
    let target_pid = if pid == 0 { caller_pid } else { pid };
    let Some(target_slot) = (unsafe { TASK_MANAGER.slot_by_pid(target_pid) }) else {
        return usize::MAX;
    };
    let (caller_sid, target_ppid, target_sid) = unsafe {
        let caller_sid = TASK_MANAGER.tasks[current_slot]
            .as_ref()
            .map(|t| t.sid)
            .unwrap_or(-1);
        let target = TASK_MANAGER.tasks[target_slot].as_ref().unwrap();
        (caller_sid, target.ppid, target.sid)
    };
    // A process may regroup itself or one of its direct children in its session.
    if target_pid != caller_pid && target_ppid != caller_pid {
        return EPERM;
    }
    if target_sid != caller_sid {
        return EPERM;
    }
    let new_pgid = if pgid == 0 { target_pid } else { pgid };
    // Joining an existing group is only allowed inside the same session.
    if new_pgid != target_pid {
        let exists_same_session = unsafe {
            TASK_MANAGER
                .tasks
                .iter()
                .flatten()
                .any(|t| t.pgid == new_pgid && t.sid == target_sid)
        };
        if !exists_same_session {
            return EPERM;
        }
    }
    unsafe {
        if let Some(ref mut target) = TASK_MANAGER.tasks[target_slot] {
            target.pgid = new_pgid;
            return 0;
        }
    }
    usize::MAX
}

pub fn sys_setsid(current_slot: usize) -> usize {
    unsafe {
        let Some(ref mut task) = TASK_MANAGER.tasks[current_slot] else {
            return usize::MAX;
        };
        // A process-group leader may not create a new session.
        if task.pgid == task.pid {
            return EPERM;
        }
        task.sid = task.pid;
        task.pgid = task.pid;
        task.tty_id = -1;
        task.pty_id = -1;
        task.pid as usize
    }
}

pub fn sys_dup(current_slot: usize, oldfd: usize) -> usize {
    let newfd = unsafe {
        let Some(ref mut task) = TASK_MANAGER.tasks[current_slot] else {
            return EBADF;
        };
        if task.fd_table.get(oldfd).is_none() {
            return EBADF;
        }
        match task.fd_table.alloc_fd() {
            Some(fd) => fd,
            None => return ENOMEM,
        }
    };
    sys_dup2(current_slot, oldfd, newfd)
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TimeVal {
    tv_sec: i32,
    tv_usec: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TimeSpec {
    tv_sec: i32,
    tv_nsec: i32,
}

fn monotonic_ms() -> u64 {
    crate::time::uptime_ms()
}

pub fn sys_gettimeofday(tv: *mut TimeVal) -> usize {
    if tv.is_null() {
        return EFAULT;
    }
    let ms = crate::time::realtime_ms();
    unsafe {
        *tv = TimeVal {
            tv_sec: (ms / 1000) as i32,
            tv_usec: ((ms % 1000) * 1000) as i32,
        };
    }
    0
}

pub fn sys_clock_gettime(clock_id: i32, tp: *mut TimeSpec) -> usize {
    if tp.is_null() {
        return EFAULT;
    }
    let ms = match clock_id {
        0 => crate::time::realtime_ms(), // CLOCK_REALTIME
        1 => monotonic_ms(),             // CLOCK_MONOTONIC
        _ => return EINVAL,
    };
    unsafe {
        *tp = TimeSpec {
            tv_sec: (ms / 1000) as i32,
            tv_nsec: ((ms % 1000) * 1_000_000) as i32,
        };
    }
    0
}

const FUTEX_WAIT: u32 = 0;
const FUTEX_WAKE: u32 = 1;
const FUTEX_PRIVATE_FLAG: u32 = 128;
const FUTEX_CLOCK_REALTIME: u32 = 256;
const FUTEX_CMD_MASK: u32 = !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME);

fn futex_key(thread_slot: usize, uaddr: *mut u32, op: u32) -> Result<u64, usize> {
    let addr = uaddr as u32;
    if addr == 0 || addr & 3 != 0 {
        return Err(EINVAL);
    }
    if addr >= KERNEL_MMIO_BASE {
        return Err(EFAULT);
    }
    let task = unsafe {
        TASK_MANAGER
            .tasks
            .get(thread_slot)
            .and_then(|task| task.as_ref())
            .ok_or(EFAULT)?
    };
    let phys = task.pd().translate(addr).ok_or(EFAULT)?;
    if op & FUTEX_PRIVATE_FLAG != 0 {
        Ok((1u64 << 63) | ((task.pid as u32 as u64) << 32) | addr as u64)
    } else {
        Ok(phys as u64)
    }
}

/// Linux-compatible i386 futex wait/wake subset.
///
/// The wait key is the physical address of the futex word, so aliases of a
/// MAP_SHARED page across processes rendezvous on the same queue. Private
/// futexes use a process-scoped virtual key. Wait/check and queue insertion are
/// serialized by the SMP kernel lock, which closes the lost-wakeup window.
fn sys_futex(
    thread_slot: usize,
    esp: u32,
    uaddr: *mut u32,
    op: u32,
    val: u32,
    timeout: *const TimeSpec,
) -> u32 {
    let state = unsafe { &mut *(esp as *mut CPUState) };
    let cmd = op & FUTEX_CMD_MASK;
    if op & FUTEX_CLOCK_REALTIME != 0 {
        state.eax = ENOSYS as u32;
        return esp;
    }

    // FUTEX_WAIT uses a relative timeout. Keep it in the task so a timer tick
    // can complete the blocked syscall without polling/yielding in userspace.
    let wait_deadline_ms = if cmd == FUTEX_WAIT && !timeout.is_null() {
        let request = unsafe { *timeout };
        if request.tv_sec < 0 || request.tv_nsec < 0 || request.tv_nsec >= 1_000_000_000 {
            state.eax = EINVAL as u32;
            return esp;
        }
        let wait_ms = (request.tv_sec as u64)
            .saturating_mul(1000)
            .saturating_add((request.tv_nsec as u64 + 999_999) / 1_000_000);
        if wait_ms == 0 {
            state.eax = ETIMEDOUT as u32;
            return esp;
        }
        Some(monotonic_ms().saturating_add(wait_ms))
    } else {
        None
    };

    let key = match futex_key(thread_slot, uaddr, op) {
        Ok(key) => key,
        Err(err) => {
            state.eax = err as u32;
            return esp;
        }
    };

    match cmd {
        FUTEX_WAIT => {
            let current = unsafe { (&*(uaddr as *const AtomicU32)).load(Ordering::SeqCst) };
            if current != val {
                state.eax = EAGAIN as u32;
                return esp;
            }
            state.eax = 0;
            unsafe {
                let Some(task) = TASK_MANAGER.tasks[thread_slot].as_mut() else {
                    state.eax = EFAULT as u32;
                    return esp;
                };
                task.futex_key = key;
                task.wake_deadline_ms = wait_deadline_ms.unwrap_or(0);
                task.block(crate::multitasking::task::WaitReason::Futex);
                crate::observability::trace_on_cpu(
                    crate::multitasking::task::kernel_lock_owner_cpu(),
                    crate::observability::TRACE_FUTEX_WAIT,
                    key as u32,
                    (key >> 32) as u32,
                    thread_slot as u32,
                    wait_deadline_ms.is_some() as u32,
                );
                TASK_MANAGER.schedule(esp as *mut CPUState) as u32
            }
        }
        FUTEX_WAKE => {
            let mut woken = 0u32;
            unsafe {
                for task in TASK_MANAGER.tasks.iter_mut().flatten() {
                    if woken >= val {
                        break;
                    }
                    if task.state
                        == TaskState::Blocked(crate::multitasking::task::WaitReason::Futex)
                        && task.futex_key == key
                    {
                        task.futex_key = 0;
                        task.wake_deadline_ms = 0;
                        task.wake();
                        woken += 1;
                    }
                }
            }
            crate::observability::trace_on_cpu(
                crate::multitasking::task::kernel_lock_owner_cpu(),
                crate::observability::TRACE_FUTEX_WAKE,
                key as u32,
                (key >> 32) as u32,
                val,
                woken,
            );
            state.eax = woken;
            esp
        }
        _ => {
            state.eax = ENOSYS as u32;
            esp
        }
    }
}

pub fn sys_nanosleep_block(
    thread_slot: usize,
    esp: u32,
    req: *const TimeSpec,
    rem: *mut TimeSpec,
) -> u32 {
    if req.is_null() {
        unsafe { (*(esp as *mut CPUState)).eax = EFAULT as u32 };
        return esp;
    }
    let request = unsafe { *req };
    if request.tv_sec < 0 || request.tv_nsec < 0 || request.tv_nsec >= 1_000_000_000 {
        unsafe { (*(esp as *mut CPUState)).eax = EINVAL as u32 };
        return esp;
    }
    let wait_ms = (request.tv_sec as u64)
        .saturating_mul(1000)
        .saturating_add((request.tv_nsec as u64 + 999_999) / 1_000_000);
    if !rem.is_null() {
        unsafe {
            *rem = TimeSpec::default();
        }
    }
    unsafe {
        let state = &mut *(esp as *mut CPUState);
        state.eax = 0;
        if wait_ms == 0 {
            return esp;
        }
        let Some(task) = TASK_MANAGER.tasks[thread_slot].as_mut() else {
            state.eax = EINVAL as u32;
            return esp;
        };
        task.wake_deadline_ms = monotonic_ms().saturating_add(wait_ms);
        task.block(crate::multitasking::task::WaitReason::Timer);
        TASK_MANAGER.schedule(esp as *mut CPUState) as u32
    }
}

pub fn sys_tty_setfg(current_slot: usize, pgid: i32) -> usize {
    if crate::tty::set_foreground(current_slot, pgid) {
        0
    } else {
        EPERM
    }
}

pub fn sys_tty_getfg(current_slot: usize) -> usize {
    crate::tty::foreground(current_slot)
        .map(|pgid| pgid as usize)
        .unwrap_or(usize::MAX)
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MountInfoUser {
    path: [u8; 96],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MountArgsUser {
    fstype: *const u8,
    flags: u32,
    data: *const u8,
}

pub fn sys_mount_list(out: *mut MountInfoUser, max: usize) -> usize {
    let mounts = crate::filesystem::vfs::MOUNT_REGISTRY.get().lock();
    let total = mounts.len();
    if out.is_null() || max == 0 {
        return total;
    }
    let n = total.min(max);
    for (i, mp) in mounts.iter().take(n).enumerate() {
        let mut path = [0u8; 96];
        let bytes = mp.as_bytes();
        let len = bytes.len().min(path.len() - 1);
        path[..len].copy_from_slice(&bytes[..len]);
        unsafe {
            *out.add(i) = MountInfoUser { path };
        }
    }
    n
}

pub fn sys_mount(
    current_slot: usize,
    source_ptr: *const u8,
    target_ptr: *const u8,
    args_ptr: *const MountArgsUser,
) -> usize {
    let source_raw = copy_cstr_from_user(source_ptr);
    let target_raw = copy_cstr_from_user(target_ptr);
    if source_raw.is_empty() || target_raw.is_empty() {
        return EINVAL;
    }

    // Reserved for filesystem-specific mount options. Keep the ABI extensible
    // without consuming ESI/EDI in userspace inline asm on i386.
    if !args_ptr.is_null() {
        let args = unsafe { *args_ptr };
        let _ = (args.fstype, args.flags, args.data);
    }

    // Block devices are addressed by their DevFS node. Accept both /dev/sda
    // and the short sda form for the small Felix userspace API.
    let source = source_raw
        .strip_prefix("/dev/")
        .unwrap_or(source_raw.as_str())
        .trim_matches('/');
    if source.is_empty() || source.contains('/') {
        return EINVAL;
    }
    let target = resolve_task_path(current_slot, &target_raw);

    if crate::filesystem::init::mount_device_at(source, &target) {
        0
    } else {
        EINVAL
    }
}

pub fn sys_umount2(current_slot: usize, path_ptr: *const u8, _flags: u32) -> usize {
    let raw = copy_cstr_from_user(path_ptr);
    if raw.is_empty() {
        return EINVAL;
    }
    let path = resolve_task_path(current_slot, &raw);
    if path == "/" || path == "/dev" || path == "/proc" {
        // Keep the boot-critical pseudo/root filesystems pinned for now.
        return EPERM;
    }
    if VFS.get().unmount(&path) {
        crate::filesystem::init::forget_device_mount(&path);
        0
    } else {
        ENOENT
    }
}

// ====================== EXIT ======================
fn finish_process(leader_slot: usize, status: i32, term_signal: u32) {
    unsafe {
        let dead_pid = TASK_MANAGER.tasks[leader_slot]
            .as_ref()
            .map(|t| t.pid)
            .unwrap_or(-1);
        crate::drivers::input::revoke(dead_pid);
        crate::drivers::wm::destroy_windows_of(leader_slot as i8);
        if let Some(ref mut leader) = TASK_MANAGER.tasks[leader_slot] {
            let fds = leader.fd_table.take_all();
            for desc in fds {
                close_descriptor(desc);
            }
            leader.running = false;
            leader.state = TaskState::Zombie;
            leader.stopped = false;
            leader.thread_exited = true;
            leader.zombie = true;
            leader.term_signal = term_signal;
            leader.exit_code = status;
        }
        TASK_MANAGER.reparent_children_of(dead_pid);
        TASK_MANAGER.wake_waiters(crate::multitasking::task::WaitReason::Child);
        TASK_MANAGER.wake_waiters(crate::multitasking::task::WaitReason::Thread);
    }
}

/// Mark current task as zombie and switch to another task.
/// Returns the new task's CPU-state pointer so the syscall iretd
/// resumes a different task (never the dead one).
pub fn sys_exit(current_slot: usize, esp: u32, status: i32) -> u32 {
    unsafe {
        if current_slot != 0 {
            let members = TASK_MANAGER.thread_slots(current_slot);
            for slot in members {
                if let Some(ref mut thread) = TASK_MANAGER.tasks[slot] {
                    thread.running = false;
                    thread.state = TaskState::Zombie;
                    thread.stopped = false;
                    thread.thread_exited = true;
                    thread.thread_exit_value = status as u32;
                }
            }
            finish_process(current_slot, status, 0);
        }
        TASK_MANAGER.schedule(esp as *mut CPUState) as u32
    }
}

/// Linux `exit(2)` semantics: terminate only the calling thread.  The process
/// becomes waitable after the last live thread exits.
pub fn sys_thread_exit(thread_slot: usize, esp: u32, value: u32) -> u32 {
    unsafe {
        if thread_slot == 0
            || TASK_MANAGER
                .tasks
                .get(thread_slot)
                .and_then(|t| t.as_ref())
                .is_none()
        {
            return TASK_MANAGER.schedule(esp as *mut CPUState) as u32;
        }
        let leader_slot = TASK_MANAGER.process_slot(thread_slot);
        if let Some(ref mut thread) = TASK_MANAGER.tasks[thread_slot] {
            thread.running = false;
            thread.state = TaskState::Zombie;
            thread.stopped = false;
            thread.thread_exited = true;
            thread.thread_exit_value = value;
        }
        TASK_MANAGER.wake_waiters(crate::multitasking::task::WaitReason::Thread);
        if TASK_MANAGER.live_thread_count(leader_slot) == 0 {
            finish_process(leader_slot, value as i32, 0);
        }
        TASK_MANAGER.schedule(esp as *mut CPUState) as u32
    }
}

/// Create a thread in `leader_slot`'s address space.  `entry` is a cdecl
/// function taking one pointer-sized argument; returning from it is invalid,
/// so libfelix always terminates through SYS_THREAD_EXIT.
pub fn sys_thread_create(leader_slot: usize, entry: u32, arg: u32) -> usize {
    if leader_slot == 0 || entry == 0 {
        return EINVAL;
    }
    unsafe {
        let slot_i8 = TASK_MANAGER.get_free_slot();
        if slot_i8 < 0 {
            return EAGAIN;
        }
        let slot = slot_i8 as usize;
        let tid = TASK_MANAGER.alloc_pid();
        let Some(leader) = TASK_MANAGER.tasks[leader_slot].as_ref() else {
            return EINVAL;
        };
        if leader.zombie {
            return EINVAL;
        }

        let page_dir = leader.page_dir;
        let page_dir_phys = leader.page_dir_phys;
        let pid = leader.pid;
        let ppid = leader.ppid;
        let pgid = leader.pgid;
        let sid = leader.sid;
        let parent = leader.parent;
        let tty_id = leader.tty_id;
        let pty_id = leader.pty_id;
        let name = leader.name;

        let stack_top =
            USER_THREAD_STACK_BASE.saturating_sub(slot as u32 * USER_THREAD_STACK_STRIDE);
        let stack_bottom = stack_top - USER_THREAD_STACK_PAGES * PAGE_SIZE as u32;
        for page in 0..USER_THREAD_STACK_PAGES {
            let addr = stack_bottom + page * PAGE_SIZE as u32;
            if (*page_dir).translate(addr).is_some() {
                return EBUSY;
            }
            (*page_dir).alloc_and_map_user_page(addr);
        }

        let mut thread = Task::new_thread(page_dir, page_dir_phys);
        crate::debugln!(
            "[thread] create-args leader={} slot={} entry={:#x} arg={:#x} kstack_base={:#x}",
            leader_slot,
            slot,
            entry,
            arg,
            thread.stack_base
        );
        let kernel_stack_top = thread.stack_base + crate::multitasking::task::STACK_SIZE as u32;
        thread.kernel_stack = kernel_stack_top;
        let state_ptr = (kernel_stack_top as usize
            - crate::multitasking::task::HEADROOM
            - core::mem::size_of::<CPUState>()) as *mut CPUState;

        // Model a cdecl call frame.  The fake return address is never used by
        // the libfelix trampoline; keeping it zero makes accidental returns
        // fail deterministically instead of jumping into arbitrary memory.
        let user_esp = (stack_top & !15).saturating_sub(20);
        *(user_esp as *mut u32) = 0;
        *((user_esp + 4) as *mut u32) = arg;
        *state_ptr = CPUState {
            eax: 0,
            ebx: 0,
            ecx: 0,
            edx: 0,
            esi: 0,
            edi: 0,
            ebp: 0,
            eip: entry,
            cs: 0x1B,
            eflags: 0x202,
            esp: user_esp,
            ss: 0x23,
        };

        thread.cpu_state_ptr = state_ptr as u32;
        thread.running = true;
        thread.state = TaskState::Runnable;
        thread.pid = pid;
        thread.tid = tid;
        thread.leader_slot = leader_slot as i8;
        thread.ppid = ppid;
        thread.pgid = pgid;
        thread.sid = sid;
        thread.parent = parent;
        thread.tty_id = tty_id;
        thread.pty_id = pty_id;
        thread.name = name;
        thread.user_stack_bottom = stack_bottom;
        thread.user_stack_top = stack_top;
        TASK_MANAGER.tasks[slot] = Some(thread);
        TASK_MANAGER.task_count += 1;
        println!("[thread] create pid={} tid={} slot={}", pid, tid, slot);
        tid as usize
    }
}

/// Eager-copy fork. MAP_SHARED pages retain their cache frame; all other user
/// pages receive private physical copies. This avoids COW fault complexity and
/// is suitable for the small processes Popug OS currently targets.
pub fn sys_fork(leader_slot:usize,thread_slot:usize,state:&CPUState)->usize{
    unsafe{
        if leader_slot==0||thread_slot!=leader_slot||TASK_MANAGER.live_thread_count(leader_slot)!=1{return EAGAIN;}
        let slot_i8=TASK_MANAGER.get_free_slot();if slot_i8<0{return EAGAIN;}let slot=slot_i8 as usize;
        let pid=TASK_MANAGER.alloc_pid();let Some(parent)=TASK_MANAGER.tasks[leader_slot].as_ref()else{return ESRCH;};
        let parent_pd=parent.page_dir;let parent_pid=parent.pid;let ppid=parent.pid;let pgid=parent.pgid;let sid=parent.sid;let cwd=parent.cwd.clone();let tty=parent.tty_id;let pty=parent.pty_id;let heap=parent.heap_next;let mmap_next=parent.mmap_next;let mmap_free=parent.mmap_free.clone();let fds=parent.fd_table.clone();let name=parent.name;let pending=parent.pending_signals;let blocked=parent.blocked_signals;let handlers=parent.signal_handlers;let file_umask=parent.file_umask;
        let mut child=Task::new();let child_pd_phys=child.page_dir_phys;copy_kernel_mappings(child.pd_mut(),child_pd_phys);
        for pd_index in 0..768usize{
            let pde=(*parent_pd).entries[pd_index];if pde&PDEFlags::PRESENT==0||pde&PDEFlags::DIR_PAGE_SIZE!=0||pde&PDEFlags::USER==0{continue;}
            let table=PageDirectory::pt_from_pde(pde);
            for pt_index in 0..1024usize{
                let raw=(*table)[pt_index];if raw&PTEFlags::PRESENT==0||raw&PTEFlags::USER==0{continue;}let source_frame=(raw&0xfffff000)>>12;
                let frame=if crate::memory::shared::clone_shared_frame(source_frame){source_frame}else{let new_frame=PAGING.lock().alloc_frame();core::ptr::copy_nonoverlapping(crate::memory::paging::phys_to_virt(source_frame<<12)as*const u8,crate::memory::paging::phys_to_virt(new_frame<<12)as*mut u8,PAGE_SIZE);new_frame};
                let va=((pd_index as u32)<<22)|((pt_index as u32)<<12);child.pd_mut().map_raw_user_page(va,frame,raw);let _=child.page_refcounts.inc(va);
            }
        }
        child.init(state.eip,state.esp,heap);* (child.cpu_state_ptr as *mut CPUState)=*state;(*(child.cpu_state_ptr as *mut CPUState)).eax=0;
        child.running=true;child.state=TaskState::Runnable;child.pid=pid;child.tid=pid;child.leader_slot=slot as i8;child.ppid=ppid;child.pgid=pgid;child.sid=sid;child.parent=leader_slot as i8;child.cwd=cwd;child.tty_id=tty;child.pty_id=pty;child.heap_next=heap;child.mmap_next=mmap_next;child.mmap_free=mmap_free;child.fd_table=fds;child.name=name;child.pending_signals=pending;child.blocked_signals=blocked;child.signal_handlers=handlers;child.file_umask=file_umask;
        TASK_MANAGER.tasks[slot]=Some(child);TASK_MANAGER.task_count+=1;crate::debugln!("[fork] parent={} child={} slot={}",parent_pid,pid,slot);pid as usize
    }
}

pub fn sys_thread_join(
    leader_slot: usize,
    caller_slot: usize,
    tid: i32,
    value_out: *mut u32,
) -> usize {
    if tid <= 0 {
        return EINVAL;
    }
    loop {
        let target = unsafe { TASK_MANAGER.slot_by_tid(tid) };
        let Some(slot) = target else {
            return ESRCH;
        };
        if slot == caller_slot {
            return EDEADLK;
        }
        let state = unsafe {
            TASK_MANAGER.tasks[slot].as_ref().map(|t| {
                (
                    t.leader_slot == leader_slot as i8,
                    t.is_thread && !t.thread_detached,
                    t.thread_exited,
                    t.thread_exit_value,
                )
            })
        };
        let Some((same_process, joinable, exited, value)) = state else {
            return ESRCH;
        };
        if !same_process || !joinable {
            return EINVAL;
        }
        if exited {
            if !unsafe { TASK_MANAGER.reap_thread(slot) } {
                return EAGAIN;
            }
            if !value_out.is_null() {
                unsafe {
                    *value_out = value;
                }
            }
            return tid as usize;
        }
        return EAGAIN;
    }
}

pub fn sys_thread_detach(leader_slot: usize, caller_slot: usize, tid: i32) -> usize {
    if tid <= 0 {
        return EINVAL;
    }
    let Some(slot) = (unsafe { TASK_MANAGER.slot_by_tid(tid) }) else {
        return ESRCH;
    };
    let Some(task) = (unsafe { TASK_MANAGER.tasks[slot].as_mut() }) else {
        return ESRCH;
    };
    if slot == caller_slot || task.leader_slot != leader_slot as i8 || !task.is_thread {
        return EINVAL;
    }
    if task.thread_detached {
        return EINVAL;
    }
    task.thread_detached = true;
    if task.thread_exited {
        unsafe {
            TASK_MANAGER.reap_thread(slot);
        }
    }
    0
}

// ====================== WAIT ======================
/// Block until a child matching `pid` becomes a zombie, then reap it.
/// `pid == -1` waits for any child.
/// Returns the reaped child's slot (pid), or usize::MAX if no such child can ever appear.
pub const WNOHANG: u32 = 1;
pub const WUNTRACED: u32 = 2;
pub const WCONTINUED: u32 = 8;

fn signal_slot(slot: usize, sig: u32) -> bool {
    if slot == 0 || slot >= MAX_TASKS as usize {
        return false;
    }
    match sig {
        crate::signal::SIGKILL => crate::signal::force_kill(slot as i8, sig),
        crate::signal::SIGSTOP => crate::signal::stop_task(slot as i8),
        crate::signal::SIGTSTP | crate::signal::SIGTTIN | crate::signal::SIGTTOU => {
            // Catchable job-control stop signals respect SIG_IGN/custom
            // handlers. Only their default action is an immediate stop.
            let handler = unsafe {
                TASK_MANAGER.tasks[slot]
                    .as_ref()
                    .map(|t| t.signal_handlers[(sig - 1) as usize])
                    .unwrap_or(0)
            };
            if handler == crate::signal::SIG_IGN {
                true
            } else if handler != crate::signal::SIG_DFL {
                crate::signal::send_signal(slot as i8, sig)
            } else {
                crate::signal::stop_task_with_signal(slot as i8, sig)
            }
        }
        crate::signal::SIGCONT => {
            // SIGCONT always resumes a stopped process. If userspace installed
            // a handler, deliver it after the resume; SIG_IGN suppresses only
            // handler delivery, never the resume itself.
            let handler = unsafe {
                TASK_MANAGER.tasks[slot]
                    .as_ref()
                    .map(|t| t.signal_handlers[(sig - 1) as usize])
                    .unwrap_or(crate::signal::SIG_DFL)
            };
            let resumed = crate::signal::continue_task(slot as i8);
            if resumed && handler != crate::signal::SIG_DFL && handler != crate::signal::SIG_IGN {
                let _ = crate::signal::send_signal(slot as i8, sig);
            }
            resumed
        }
        _ => crate::signal::send_signal(slot as i8, sig),
    }
}

/// Unix-like kill semantics over stable PIDs:
/// pid > 0 targets one process, pid == 0 targets caller's process group,
/// pid < -1 targets process group -pid. kill(-1, sig) targets every userspace
/// process except the caller, which is useful for init/shutdown later.
pub fn sys_kill(current_slot: usize, pid: i32, sig: u32) -> usize {
    if sig == 0 || sig > 31 {
        return EINVAL;
    }
    let caller_pid = unsafe {
        TASK_MANAGER.tasks[current_slot]
            .as_ref()
            .map(|t| t.pid)
            .unwrap_or(-1)
    };
    let slots: Vec<usize> = if pid > 0 {
        unsafe { TASK_MANAGER.slot_by_pid(pid).into_iter().collect() }
    } else if pid == 0 {
        let pgid = unsafe {
            TASK_MANAGER.tasks[current_slot]
                .as_ref()
                .map(|t| t.pgid)
                .unwrap_or(-1)
        };
        unsafe { TASK_MANAGER.slots_in_pgid(pgid) }
    } else if pid == -1 {
        unsafe {
            TASK_MANAGER
                .tasks
                .iter()
                .enumerate()
                .filter_map(|(slot, t)| {
                    t.as_ref()
                        .filter(|t| {
                            slot != 0
                                && t.leader_slot == slot as i8
                                && t.pid != caller_pid
                                && !t.zombie
                        })
                        .map(|_| slot)
                })
                .collect()
        }
    } else {
        unsafe { TASK_MANAGER.slots_in_pgid(-pid) }
    };
    if slots.is_empty() {
        return usize::MAX;
    }
    let mut any = false;
    for slot in slots {
        any |= signal_slot(slot, sig);
    }
    if any { 0 } else { usize::MAX }
}

#[repr(C)]
pub struct SigActionUser {
    sa_handler: u32,
    sa_mask: u32,
    sa_flags: u32,
}

/// sigaction(sig, act, oldact)
pub fn sys_sigaction(
    current_slot: usize,
    sig: u32,
    act: *const SigActionUser,
    oldact: *mut SigActionUser,
) -> usize {
    if sig == 0 || sig > 31 || sig == crate::signal::SIGKILL || sig == crate::signal::SIGSTOP {
        return usize::MAX;
    }
    let idx = (sig - 1) as usize;
    unsafe {
        let leader=TASK_MANAGER.process_slot(current_slot);
        if let Some(ref mut t) = TASK_MANAGER.tasks[leader] {
            if !oldact.is_null() {
                *oldact = SigActionUser {
                    sa_handler: t.signal_handlers[idx],
                    sa_mask: 0,
                    sa_flags: 0,
                };
            }
            if !act.is_null() {
                t.signal_handlers[idx] = (*act).sa_handler;
            }
            return 0;
        }
    }
    usize::MAX
}

pub fn sys_sigprocmask(current_slot:usize,how:i32,set:*const u32,old:*mut u32,size:usize)->usize{
    if size!=core::mem::size_of::<u32>(){return EINVAL;}
    unsafe{let leader=TASK_MANAGER.process_slot(current_slot);let Some(task)=TASK_MANAGER.tasks.get_mut(leader).and_then(Option::as_mut)else{return ESRCH;};if !old.is_null(){*old=task.blocked_signals;}if !set.is_null(){let mut mask=*set;mask&=!(crate::signal::sigbit(crate::signal::SIGKILL)|crate::signal::sigbit(crate::signal::SIGSTOP));task.blocked_signals=match how{0=>mask,1=>task.blocked_signals|mask,2=>task.blocked_signals&!mask,_=>return EINVAL};}0}
}
pub fn sys_sigpending(current_slot:usize,out:*mut u32)->usize{if out.is_null(){return EFAULT;}unsafe{let leader=TASK_MANAGER.process_slot(current_slot);let Some(task)=TASK_MANAGER.tasks.get(leader).and_then(Option::as_ref)else{return ESRCH;};*out=task.pending_signals&task.blocked_signals;0}}

/// waitpid-like syscall that returns the child's actual exit status through
/// `status_ptr`. The child is reaped only when an exit is observed.
pub fn sys_wait_status(current_slot: usize, pid: i32, status_ptr: *mut i32, options: u32) -> usize {
    let (parent_pid, parent_pgid) = unsafe {
        TASK_MANAGER
            .tasks
            .get(current_slot)
            .and_then(|t| t.as_ref())
            .map(|t| (t.pid, t.pgid))
            .unwrap_or((-1, -1))
    };
    if parent_pid < 0 {
        return usize::MAX;
    }

    let matches_selector = |child: &Task| -> bool {
        if child.ppid != parent_pid {
            return false;
        }
        match pid {
            p if p > 0 => child.pid == p,
            -1 => true,
            0 => child.pgid == parent_pgid,
            p => child.pgid == -p,
        }
    };

    loop {
        enum ChildEvent {
            Exited(usize, i32, i32, u32),
            Stopped(usize, i32, u32),
            Continued(usize, i32),
        }

        let event = unsafe {
            let mut found = None;
            for (slot, task) in TASK_MANAGER.tasks.iter().enumerate() {
                if slot == 0 {
                    continue;
                }
                let Some(child) = task.as_ref() else {
                    continue;
                };
                if !matches_selector(child) {
                    continue;
                }

                if child.zombie {
                    found = Some(ChildEvent::Exited(
                        slot,
                        child.pid,
                        child.exit_code,
                        child.term_signal,
                    ));
                    break;
                }
                if options & WUNTRACED != 0 && child.wait_stopped_pending {
                    found = Some(ChildEvent::Stopped(slot, child.pid, child.stop_signal));
                    break;
                }
                if options & WCONTINUED != 0 && child.wait_continued_pending {
                    found = Some(ChildEvent::Continued(slot, child.pid));
                    break;
                }
            }
            found
        };

        if let Some(event) = event {
            match event {
                ChildEvent::Exited(slot, child_pid, exit_code, term_signal) => {
                    if !unsafe { TASK_MANAGER.reap(slot) } {
                        return if options & WNOHANG != 0 { 0 } else { EAGAIN };
                    }
                    if !status_ptr.is_null() {
                        // Unix wait status: normal exit code in bits 8..15;
                        // signal termination in low 7 bits.
                        let status = if term_signal != 0 {
                            (term_signal & 0x7f) as i32
                        } else {
                            (exit_code & 0xff) << 8
                        };
                        unsafe {
                            *status_ptr = status;
                        }
                    }
                    return child_pid as usize;
                }
                ChildEvent::Stopped(slot, child_pid, sig) => {
                    if !status_ptr.is_null() {
                        // POSIX/Linux wait status: low byte 0x7f, stop signal in high byte.
                        unsafe {
                            *status_ptr = (((sig & 0xff) << 8) | 0x7f) as i32;
                        }
                    }
                    unsafe {
                        if let Some(child) = TASK_MANAGER.tasks[slot].as_mut() {
                            child.wait_stopped_pending = false;
                        }
                    }
                    return child_pid as usize;
                }
                ChildEvent::Continued(slot, child_pid) => {
                    if !status_ptr.is_null() {
                        unsafe {
                            *status_ptr = 0xffff;
                        }
                    }
                    unsafe {
                        if let Some(child) = TASK_MANAGER.tasks[slot].as_mut() {
                            child.wait_continued_pending = false;
                        }
                    }
                    return child_pid as usize;
                }
            }
        }

        let has_matching_child = unsafe {
            TASK_MANAGER.tasks.iter().enumerate().any(|(slot, task)| {
                slot != 0 && task.as_ref().map_or(false, |t| matches_selector(t))
            })
        };
        if !has_matching_child {
            return (-10isize) as usize; // ECHILD
        }
        if options & WNOHANG != 0 {
            return 0;
        }

        return EAGAIN;
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct TaskInfoUser {
    pid: i32,
    ppid: i32,
    pgid: i32,
    sid: i32,
    state: u8,
    _pad: [u8; 3],
    exit_code: i32,
    tty_id: i16,
    _pad2: [u8; 2],
    name: [u8; 32],
    cwd: [u8; 128],
}

/// Enumerate the fixed Felix task table for userspace `ps`.
pub fn sys_task_list(out: *mut TaskInfoUser, max: usize) -> usize {
    let total = unsafe {
        TASK_MANAGER
            .tasks
            .iter()
            .enumerate()
            .filter(|(slot, task)| {
                task.as_ref()
                    .map_or(false, |t| t.leader_slot == *slot as i8)
            })
            .count()
    };
    if out.is_null() || max == 0 {
        return total;
    }

    let mut written = 0usize;
    unsafe {
        for (slot, task) in TASK_MANAGER.tasks.iter().enumerate() {
            let Some(t) = task.as_ref() else { continue };
            if t.leader_slot != slot as i8 {
                continue;
            }
            if written >= max {
                break;
            }
            let state = if t.zombie {
                2
            } else if t.stopped {
                1
            } else {
                0
            };
            let mut cwd = [0u8; 128];
            let cwd_bytes = t.cwd.as_bytes();
            let cwd_len = cwd_bytes.len().min(cwd.len() - 1);
            cwd[..cwd_len].copy_from_slice(&cwd_bytes[..cwd_len]);
            *out.add(written) = TaskInfoUser {
                pid: t.pid,
                ppid: t.ppid,
                pgid: t.pgid,
                sid: t.sid,
                state,
                _pad: [0; 3],
                exit_code: t.exit_code,
                tty_id: t.tty_id,
                _pad2: [0; 2],
                name: t.name,
                cwd,
            };
            written += 1;
        }
    }
    written
}

const F_GETFL: u32 = 3;
const F_SETFL: u32 = 4;

pub fn sys_fcntl(current_slot: usize, fd: usize, cmd: u32, arg: u32) -> usize {
    unsafe {
        if let Some(ref mut current) = TASK_MANAGER.tasks[current_slot] {
            if current.fd_table.get(fd).is_none() {
                return usize::MAX;
            }
            match cmd {
                F_GETFL => {
                    let access = match current.fd_table.get(fd).copied() {
                        Some(FileDescriptor::File { mode, .. })
                        | Some(FileDescriptor::Device { mode, .. }) => match mode {
                            FileMode::ReadOnly => O_RDONLY as u32,
                            FileMode::WriteOnly => O_WRONLY as u32,
                            FileMode::ReadWrite => O_RDWR as u32,
                        },
                        Some(FileDescriptor::Pipe {
                            end: PipeEnd::Read, ..
                        })
                        | Some(FileDescriptor::ConsoleIn)
                        | Some(FileDescriptor::Dir { .. }) => O_RDONLY as u32,
                        Some(FileDescriptor::Pipe {
                            end: PipeEnd::Write,
                            ..
                        })
                        | Some(FileDescriptor::ConsoleOut) => O_WRONLY as u32,
                        Some(FileDescriptor::Pty { .. })
                        | Some(FileDescriptor::Socket { .. })
                        | Some(FileDescriptor::UnixSocket { .. }) => {
                            O_RDWR as u32
                        }
                        None => return EBADF,
                    };
                    return (access | current.fd_table.get_flags(fd)) as usize;
                }
                F_SETFL => {
                    // File status flags live in the shared OFD. Access mode is
                    // immutable and intentionally ignored by F_SETFL.
                    let flags = arg & crate::filesystem::file::OFD_STATUS_MASK;
                    if current.fd_table.set_flags(fd, flags) {
                        return 0;
                    }
                    return EBADF;
                }
                _ => return EINVAL,
            }
        }
    }
    usize::MAX
}

/// Linux-ish pollfd (32-bit).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

pub const POLLIN: i16 = 0x0001;
pub const POLLOUT: i16 = 0x0004;
pub const POLLERR: i16 = 0x0008;
pub const POLLHUP: i16 = 0x0010;

static POLL_DEBUG_CALLS: AtomicU32 = AtomicU32::new(0);
static POLL_DEBUG_BLOCKS: AtomicU32 = AtomicU32::new(0);
static POLL_DEBUG_NFDS: AtomicU32 = AtomicU32::new(0);
static POLL_DEBUG_REQUESTED: AtomicU32 = AtomicU32::new(0);
static POLL_DEBUG_RETURNED: AtomicU32 = AtomicU32::new(0);
static POLL_DEBUG_READY: AtomicU32 = AtomicU32::new(0);
static POLL_DEBUG_SLOT: AtomicU32 = AtomicU32::new(u32::MAX);
static POLL_DEBUG_FDS: [AtomicU32; 8] = [const { AtomicU32::new(0xffff_ffff) }; 8];

pub struct PollDebugSnapshot;

impl core::fmt::Display for PollDebugSnapshot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "poll: calls={} blocks={} slot={} nfds={} requested={:#06x} returned={:#06x} ready={}",
            POLL_DEBUG_CALLS.load(Ordering::Relaxed),
            POLL_DEBUG_BLOCKS.load(Ordering::Relaxed),
            POLL_DEBUG_SLOT.load(Ordering::Relaxed),
            POLL_DEBUG_NFDS.load(Ordering::Relaxed),
            POLL_DEBUG_REQUESTED.load(Ordering::Relaxed),
            POLL_DEBUG_RETURNED.load(Ordering::Relaxed),
            POLL_DEBUG_READY.load(Ordering::Relaxed),
        )?;
        for packed in &POLL_DEBUG_FDS {
            let packed = packed.load(Ordering::Relaxed);
            if packed == 0xffff_ffff {
                continue;
            }
            let fd = (packed & 0xffff) as u16;
            let events = ((packed >> 16) & 0xff) as u8;
            let revents = ((packed >> 24) & 0xff) as u8;
            write!(f, " fd{}:{:#04x}->{:#04x}", fd, events, revents)?;
        }
        Ok(())
    }
}

fn fd_poll_revents(current_slot: usize, fd: i32, events: i16) -> i16 {
    if fd < 0 {
        return 0;
    }
    let fd = fd as usize;
    unsafe {
        let Some(ref current) = TASK_MANAGER.tasks[current_slot] else {
            return POLLERR;
        };
        match current.fd_table.get(fd).copied() {
            Some(FileDescriptor::Pipe { pipe_id, end }) => {
                let mut rev = 0i16;
                match end {
                    PipeEnd::Read => {
                        if events & POLLIN != 0 && pipe::pipe_readable(pipe_id) {
                            rev |= POLLIN;
                        }
                    }
                    PipeEnd::Write => {
                        if events & POLLOUT != 0 && pipe::pipe_writable(pipe_id) {
                            rev |= POLLOUT;
                        }
                    }
                }
                rev
            }
            Some(FileDescriptor::UnixSocket { read_pipe, write_pipe }) => {
                let mut rev = 0i16;
                if events & POLLIN != 0 && pipe::pipe_readable(read_pipe) { rev |= POLLIN; }
                if events & POLLOUT != 0 && pipe::pipe_writable(write_pipe) { rev |= POLLOUT; }
                rev
            }
            Some(FileDescriptor::Pty { pty_id, side }) => {
                let mut rev = 0i16;
                if events & POLLIN != 0 && crate::tty::readable(pty_id, side) {
                    rev |= POLLIN;
                }
                if events & POLLOUT != 0 && crate::tty::writable(pty_id, side) {
                    rev |= POLLOUT;
                }
                rev
            }
            Some(FileDescriptor::ConsoleIn) => {
                // Always report readable for simplicity (stdin may still block on read).
                if events & POLLIN != 0 { POLLIN } else { 0 }
            }
            Some(FileDescriptor::Device { inode, .. }) if crate::drivers::input::node(inode) != 0 => {
                let node = crate::drivers::input::node(inode);
                let mut rev = 0;
                if events & POLLIN != 0 && crate::drivers::input::readable(current.pid, node) { rev |= POLLIN; }
                if events & POLLOUT != 0 && node != 1 { rev |= POLLOUT; }
                rev
            }
            Some(FileDescriptor::Device { inode, .. })
                if crate::drivers::audio::is_audio_inode(inode) =>
            {
                let mut rev = 0i16;
                if events & POLLOUT != 0 && crate::drivers::audio::stream_writable(current.pid) {
                    rev |= POLLOUT;
                }
                rev
            }
            Some(FileDescriptor::ConsoleOut)
            | Some(FileDescriptor::File { .. })
            | Some(FileDescriptor::Device { .. }) => {
                let mut rev = 0i16;
                if events & POLLIN != 0 {
                    rev |= POLLIN;
                }
                if events & POLLOUT != 0 {
                    rev |= POLLOUT;
                }
                rev
            }
            Some(FileDescriptor::Socket { socket_id }) => {
                let logical = SOCKET_TABLE
                    .try_lock()
                    .and_then(|table| table.get(socket_id).map(|s| (s.state, s.read_shutdown)));
                let logical_state = logical.map(|(state, _)| state);
                let read_shutdown = logical.is_some_and(|(_, shutdown)| shutdown);
                let mut rev = 0i16;
                if let Some(stack_guard) = crate::net::stack::NET_STACK.try_lock() {
                    if let Some(ref stack) = *stack_guard {
                        if let Some((handle, is_tcp)) = stack.get_handle(socket_id) {
                            if is_tcp {
                                let socket = stack.sockets.get::<tcp::Socket>(handle);
                                if logical_state == Some(SocketState::Listening) {
                                    // In smoltcp the listening socket itself becomes
                                    // the accepted connection. A completed handshake
                                    // therefore makes the listener readable even when
                                    // the peer has not sent application data yet.
                                    if events & POLLIN != 0
                                        && matches!(
                                            socket.state(),
                                            tcp::State::Established | tcp::State::CloseWait
                                        )
                                    {
                                        rev |= POLLIN;
                                    }
                                } else {
                                    if logical_state == Some(SocketState::Connecting)
                                        && socket.state() == tcp::State::Established
                                    {
                                        if let Some(mut table) = SOCKET_TABLE.try_lock() {
                                            if let Some(meta) = table.get_mut(socket_id) {
                                                meta.local_addr = socket.local_endpoint();
                                                meta.state = SocketState::Connected;
                                            }
                                        }
                                    }
                                    if events & POLLIN != 0
                                        && (read_shutdown
                                            || socket.can_recv()
                                            || !socket.may_recv())
                                    {
                                        rev |= POLLIN;
                                    }
                                    if events & POLLOUT != 0 && socket.can_send() {
                                        rev |= POLLOUT;
                                    }
                                    if !socket.is_open() {
                                        rev |= POLLHUP;
                                    }
                                }
                            } else {
                                // UDP: always writable, readable when a datagram is queued.
                                if events & POLLOUT != 0 {
                                    rev |= POLLOUT;
                                }
                                if events & POLLIN != 0 {
                                    let socket = stack.sockets.get::<udp::Socket>(handle);
                                    if socket.can_recv() {
                                        rev |= POLLIN;
                                    }
                                }
                            }
                        }
                    }
                }
                rev
            }
            None => POLLERR,
            _ => 0,
        }
    }
}

pub fn sys_poll(current_slot: usize, fds: *mut PollFd, nfds: usize, timeout_ms: i32) -> usize {
    let thread_slot = unsafe { TASK_MANAGER.get_current_slot() as usize };
    POLL_DEBUG_CALLS.fetch_add(1, Ordering::Relaxed);
    POLL_DEBUG_SLOT.store(current_slot as u32, Ordering::Relaxed);
    for packed in &POLL_DEBUG_FDS {
        packed.store(0xffff_ffff, Ordering::Relaxed);
    }
    let trace_reqwest = unsafe {
        TASK_MANAGER.tasks[current_slot]
            .as_ref()
            .map_or(false, |t| t.name.starts_with(b"reqwest-smoke"))
    };
    if fds.is_null() && nfds != 0 {
        return EFAULT;
    }
    let nfds = nfds.min(64);
    if timeout_ms > 0 {
        unsafe {
            if let Some(task) = TASK_MANAGER.tasks[thread_slot].as_mut() {
                if task.wake_deadline_ms == 0 {
                    task.wake_deadline_ms =
                        crate::time::uptime_ms().saturating_add(timeout_ms as u64);
                }
            }
        }
    }

    loop {
        let mut ready = 0usize;
        let mut requested_mask = 0u32;
        let mut returned_mask = 0u32;
        for i in 0..nfds {
            unsafe {
                let p = fds.add(i);
                let fd = (*p).fd;
                let events = (*p).events;
                requested_mask |= events as u16 as u32;
                if trace_reqwest {
                    crate::debugln!(
                        "[reqpoll] before fd_poll i={} fd={} events={:#x} p={:#x}",
                        i,
                        fd,
                        events,
                        p as u32
                    );
                }
                let rev = fd_poll_revents(current_slot, fd, events);
                if trace_reqwest {
                    crate::debugln!("[reqpoll] after fd_poll i={} fd={} rev={:#x}", i, fd, rev);
                }
                (*p).revents = rev;
                if i < POLL_DEBUG_FDS.len() {
                    let packed = (fd as u32 & 0xffff)
                        | (((events as u16 as u32) & 0xff) << 16)
                        | (((rev as u16 as u32) & 0xff) << 24);
                    POLL_DEBUG_FDS[i].store(packed, Ordering::Relaxed);
                }
                returned_mask |= rev as u16 as u32;
                if rev != 0 {
                    ready += 1;
                }
            }
        }
        POLL_DEBUG_NFDS.store(nfds as u32, Ordering::Relaxed);
        POLL_DEBUG_REQUESTED.store(requested_mask, Ordering::Relaxed);
        POLL_DEBUG_RETURNED.store(returned_mask, Ordering::Relaxed);
        POLL_DEBUG_READY.store(ready as u32, Ordering::Relaxed);
        if ready > 0 {
            unsafe {
                if let Some(task) = TASK_MANAGER.tasks[thread_slot].as_mut() {
                    task.wake_deadline_ms = 0;
                }
            }
            return ready;
        }
        // timeout_ms: -1 = block forever, 0 = return immediately, >0 = ms
        if timeout_ms == 0 {
            return 0;
        }
        if timeout_ms > 0 {
            let deadline = unsafe {
                TASK_MANAGER.tasks[thread_slot]
                    .as_ref()
                    .map_or(0, |task| task.wake_deadline_ms)
            };
            if crate::time::uptime_ms() >= deadline {
                unsafe {
                    if let Some(task) = TASK_MANAGER.tasks[thread_slot].as_mut() {
                        task.wake_deadline_ms = 0;
                    }
                }
                return 0;
            }
        }
        // Sleep until next timer/keyboard interrupt so other tasks can run.
        POLL_DEBUG_BLOCKS.fetch_add(1, Ordering::Relaxed);
        return BLOCK_AND_RESTART;
    }
}

/// Userspace layout of `libfelix::syscall::ExecParams`.
#[repr(C)]
pub struct ExecParamsUser {
    stdin: i32,
    stdout: i32,
    stderr: i32,
    argc: u32,
    argv: *const *const u8,
    envc: u32,
    envp: *const *const u8,
    pgid: i32,
    foreground: u32,
}

pub struct ExecParamsKernel {
    pub(crate) stdin: i32,
    pub(crate) stdout: i32,
    pub(crate) stderr: i32,
    /// Owned C-string copies of argv/envp.
    pub(crate) argv: alloc::vec::Vec<alloc::vec::Vec<u8>>,
    pub(crate) envp: alloc::vec::Vec<alloc::vec::Vec<u8>>,
    pub(crate) pgid: i32,
    pub(crate) foreground: bool,
}

pub fn read_exec_params(ptr: *const ExecParamsUser) -> ExecParamsKernel {
    if ptr.is_null() {
        return ExecParamsKernel {
            stdin: -1,
            stdout: -1,
            stderr: -1,
            argv: alloc::vec::Vec::new(),
            envp: alloc::vec::Vec::new(),
            pgid: -1,
            foreground: false,
        };
    }
    unsafe {
        let p = &*ptr;
        let mut argv = alloc::vec::Vec::new();
        let n = p.argc.min(64) as usize; // hard cap
        if !p.argv.is_null() {
            for i in 0..n {
                let sp = *p.argv.add(i);
                if sp.is_null() {
                    break;
                }
                // Copy C string (max 256 bytes each)
                let mut buf = alloc::vec::Vec::new();
                for j in 0..256 {
                    let b = *sp.add(j);
                    buf.push(b);
                    if b == 0 {
                        break;
                    }
                }
                if buf.last() != Some(&0) {
                    buf.push(0);
                }
                argv.push(buf);
            }
        }
        let mut envp = alloc::vec::Vec::new();
        let envn = p.envc.min(64) as usize;
        if !p.envp.is_null() {
            for i in 0..envn {
                let sp = *p.envp.add(i);
                if sp.is_null() {
                    break;
                }
                let mut buf = alloc::vec::Vec::new();
                for j in 0..512 {
                    let b = *sp.add(j);
                    buf.push(b);
                    if b == 0 {
                        break;
                    }
                }
                if buf.last() != Some(&0) {
                    buf.push(0);
                }
                envp.push(buf);
            }
        }
        ExecParamsKernel {
            stdin: p.stdin,
            stdout: p.stdout,
            stderr: p.stderr,
            argv,
            envp,
            pgid: p.pgid,
            foreground: p.foreground != 0,
        }
    }
}

/// Write bytes to a user virtual address via the task's page tables.
fn copy_to_user_virt(page_dir: &crate::memory::paging::PageDirectory, mut vaddr: u32, data: &[u8]) {
    use crate::memory::paging::phys_to_virt;
    let mut offset = 0usize;
    while offset < data.len() {
        let page = vaddr & !0xFFF;
        let page_off = (vaddr & 0xFFF) as usize;
        let chunk = core::cmp::min(data.len() - offset, 0x1000 - page_off);
        let pd_idx = (page >> 22) as usize;
        let pt_idx = ((page >> 12) & 0x3FF) as usize;
        let pde = page_dir.entries[pd_idx];
        let pt_phys = pde & 0xFFFF_F000;
        let pte = unsafe { *((phys_to_virt(pt_phys) as *const u32).add(pt_idx)) };
        let frame_phys = pte & 0xFFFF_F000;
        unsafe {
            core::ptr::copy_nonoverlapping(
                data.as_ptr().add(offset),
                (phys_to_virt(frame_phys) as *mut u8).add(page_off),
                chunk,
            );
        }
        offset += chunk;
        vaddr += chunk as u32;
    }
}

fn write_u32_user(page_dir: &crate::memory::paging::PageDirectory, vaddr: u32, val: u32) {
    let bytes = val.to_le_bytes();
    copy_to_user_virt(page_dir, vaddr, &bytes);
}

/// Build Linux-style initial user stack:
/// `[argc][argv...][NULL][envp...][NULL]` followed by string storage.
/// Returns the final ESP value (points at argc).
fn setup_user_stack(
    page_dir: &crate::memory::paging::PageDirectory,
    stack_top: u32,
    argv: &[alloc::vec::Vec<u8>],
    envp: &[alloc::vec::Vec<u8>],
) -> u32 {
    let mut sp = stack_top;
    let argc = argv.len();
    let mut env_addrs: alloc::vec::Vec<u32> = alloc::vec::Vec::with_capacity(envp.len());
    let mut arg_addrs: alloc::vec::Vec<u32> = alloc::vec::Vec::with_capacity(argc);

    for s in envp.iter().rev() {
        sp -= s.len() as u32;
        copy_to_user_virt(page_dir, sp, s);
        env_addrs.push(sp);
    }
    env_addrs.reverse();

    for s in argv.iter().rev() {
        sp -= s.len() as u32;
        copy_to_user_virt(page_dir, sp, s);
        arg_addrs.push(sp);
    }
    arg_addrs.reverse();

    sp &= !0xF;

    // Build from high to low because the stack grows down.
    sp -= 4;
    write_u32_user(page_dir, sp, 0); // envp terminator
    for &addr in env_addrs.iter().rev() {
        sp -= 4;
        write_u32_user(page_dir, sp, addr);
    }
    sp -= 4;
    write_u32_user(page_dir, sp, 0); // argv terminator
    for &addr in arg_addrs.iter().rev() {
        sp -= 4;
        write_u32_user(page_dir, sp, addr);
    }
    sp -= 4;
    write_u32_user(page_dir, sp, argc as u32);
    sp
}

/// Copy parent fd into child slot, bumping pipe refcounts when needed.
pub fn install_child_fd(
    parent_slot: usize,
    child_table: &mut FileDescriptorTable,
    child_fd: usize,
    parent_fd: i32,
    default: FileDescriptor,
) {
    if parent_fd < 0 {
        child_table.set(child_fd, default);
        return;
    }
    unsafe {
        if let Some(ref parent) = TASK_MANAGER.tasks[parent_slot] {
            if let Some((desc, ofd)) = parent.fd_table.clone_entry(parent_fd as usize) {
                child_table.set_shared(child_fd, desc, ofd);
                return;
            }
        }
    }
    child_table.set(child_fd, default);
}

// ====================== EXEC / SPAWN ======================

fn read_cstr_vector(ptr: *const *const u8, max_items: usize, max_len: usize) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    if ptr.is_null() {
        return out;
    }
    unsafe {
        for i in 0..max_items {
            let item = *ptr.add(i);
            if item.is_null() {
                break;
            }
            let mut bytes = Vec::new();
            for j in 0..max_len {
                let b = *item.add(j);
                bytes.push(b);
                if b == 0 {
                    break;
                }
            }
            if bytes.last() != Some(&0) {
                bytes.push(0);
            }
            out.push(bytes);
        }
    }
    out
}

/// Linux i386 execve(path, argv, envp): replace the calling process image.
/// On success the syscall trampoline returns using the new task's CPUState, so
/// the old image never observes a return. PID/session/fds/cwd are preserved.
fn sys_execve_path(
    current_slot: usize,
    path_ptr: *const u8,
    argv_ptr: *const *const u8,
    envp_ptr: *const *const u8,
) -> Option<u32> {
    if current_slot == 0 || path_ptr.is_null() {
        return None;
    }
    let raw_path = copy_cstr_from_user(path_ptr);
    if raw_path.is_empty() {
        return None;
    }
    let path = resolve_task_path(current_slot, &raw_path);
    let image = VFS.get().read_file(&path)?;
    if image.len() < 4 || &image[..4] != b"\x7fELF" {
        return None;
    }

    let mut argv = read_cstr_vector(argv_ptr, 64, 256);
    if argv.is_empty() {
        let mut arg0 = path.as_bytes().to_vec();
        arg0.push(0);
        argv.push(arg0);
    }
    let envp = read_cstr_vector(envp_ptr, 64, 512);

    let temporary_pid = sys_spawn_image(current_slot, &image, 0, 1, 2, &argv, &envp, -1, false);
    if temporary_pid == usize::MAX {
        return None;
    }

    unsafe {
        let child_slot = TASK_MANAGER.slot_by_pid(temporary_pid as i32)?;
        let mut replacement = TASK_MANAGER.tasks[child_slot].take()?;
        let old = TASK_MANAGER.tasks[current_slot].take()?;
        crate::drivers::input::revoke(old.pid);

        // exec preserves process identity and open descriptors. Signal
        // dispositions were initialized to defaults by sys_spawn; pending
        // signals remain pending across exec.
        replacement.pid = old.pid;
        replacement.tid = old.pid;
        replacement.leader_slot = current_slot as i8;
        replacement.ppid = old.ppid;
        replacement.parent = old.parent;
        replacement.pgid = old.pgid;
        replacement.sid = old.sid;
        replacement.cwd = old.cwd;
        replacement.tty_id = old.tty_id;
        replacement.pty_id = old.pty_id;
        replacement.pending_signals = old.pending_signals;
        replacement.blocked_signals = old.blocked_signals;
        replacement.file_umask = old.file_umask;
        replacement.fd_table = old.fd_table;

        let new_esp = replacement.cpu_state_ptr;
        let new_cr3 = replacement.page_dir_phys;
        let new_kstack = replacement.kernel_stack;
        TASK_MANAGER.tasks[current_slot] = Some(replacement);
        TASK_MANAGER.task_count -= 1; // discard temporary child slot
        crate::gdt::TSS.esp0 = new_kstack;
        asm!("mov cr3, {}", in(reg) new_cr3);
        println!(
            "[execve] replaced pid={} path={}",
            TASK_MANAGER.current_pid(),
            path
        );
        Some(new_esp)
    }
}

/// Reboot through the legacy keyboard controller first, then the PCI reset
/// control port. If neither mechanism resets the machine, force a triple fault.
fn sys_poweroff() -> ! {
    println!("[poweroff] powering off...");
    unsafe {
        asm!("cli", options(nomem, nostack, preserves_flags));
    }

    // Common virtual-machine ACPI power ports. Real hardware without an ACPI
    // S5 parser falls through to a halted CPU below.
    crate::io::outw(0x0604, 0x2000); // QEMU / modern Bochs
    crate::io::outw(0xB004, 0x2000); // older Bochs
    crate::io::outw(0x4004, 0x3400); // VirtualBox

    loop {
        unsafe {
            asm!("hlt", options(nomem, nostack));
        }
    }
}

fn sys_reboot() -> ! {
    println!("[reboot] rebooting...");
    unsafe {
        asm!("cli", options(nomem, nostack, preserves_flags));
    }

    // 8042 keyboard-controller CPU reset pulse. This is useful on older PCs.
    for _ in 0..100_000 {
        if crate::io::inb(0x64) & 0x02 == 0 {
            break;
        }
        core::hint::spin_loop();
    }
    crate::io::outb(0x64, 0xFE);

    // If the controller reset worked, execution stops during this delay.
    for _ in 0..100_000 {
        core::hint::spin_loop();
    }

    // PCI reset control register: SYS_RST + FULL_RST.
    crate::io::outb(0xCF9, 0x02);
    crate::io::outb(0xCF9, 0x06);

    for _ in 0..100_000 {
        core::hint::spin_loop();
    }

    // Last resort: an empty IDT makes this exception escalate to triple fault.
    let null_idt = [0u8; 6];
    unsafe {
        asm!("lidt [{}]", in(reg) null_idt.as_ptr(), options(readonly, nostack));
        asm!("int3", options(noreturn));
    }
}

/// Felix-private spawn from an ELF image in memory.
/// Returns the new task's slot (pid) on success, or usize::MAX on failure.
/// `stdin_fd`/`stdout_fd`/`stderr_fd`: parent fd to install as child's 0/1/2,
/// or `-1` for default ConsoleIn / ConsoleOut.
pub fn sys_spawn(
    parent_slot: usize,
    buf_ptr: *const u8,
    count: usize,
    stdin_fd: i32,
    stdout_fd: i32,
    stderr_fd: i32,
    argv: &[alloc::vec::Vec<u8>],
    envp: &[alloc::vec::Vec<u8>],
    requested_pgid: i32,
    foreground: bool,
) -> usize {
    if count == 0 || buf_ptr.is_null() {
        return usize::MAX;
    }
    // Do not retain a userspace slice while constructing the child page tables:
    // allocator/page-table work can make that pointer unsafe to dereference.
    // New code should use SYS_SPAWN_PATH, which reads the ELF exactly once.
    let mut owned = alloc::vec![0u8; count];
    unsafe {
        core::ptr::copy_nonoverlapping(buf_ptr, owned.as_mut_ptr(), count);
    }
    sys_spawn_image(
        parent_slot,
        &owned,
        stdin_fd,
        stdout_fd,
        stderr_fd,
        argv,
        envp,
        requested_pgid,
        foreground,
    )
}

pub fn sys_spawn_path(
    parent_slot: usize,
    path_ptr: *const u8,
    stdin_fd: i32,
    stdout_fd: i32,
    stderr_fd: i32,
    argv: &[alloc::vec::Vec<u8>],
    envp: &[alloc::vec::Vec<u8>],
    requested_pgid: i32,
    foreground: bool,
) -> usize {
    use crate::smp::{KernelWork, trace_kernel_work};
    trace_kernel_work(KernelWork::SpawnPath, 0);
    if path_ptr.is_null() {
        return usize::MAX;
    }
    let raw_path = copy_cstr_from_user(path_ptr);
    if raw_path.is_empty() {
        return usize::MAX;
    }
    let path = resolve_task_path(parent_slot, &raw_path);
    trace_kernel_work(KernelWork::SpawnRead, 0);
    let image = match VFS.get().read_file(&path) {
        Some(image) => image,
        None => return usize::MAX,
    };
    if image.len() < 4 || &image[..4] != b"\x7fELF" {
        return usize::MAX;
    }
    let pid = sys_spawn_image(
        parent_slot,
        &image,
        stdin_fd,
        stdout_fd,
        stderr_fd,
        argv,
        envp,
        requested_pgid,
        foreground,
    );
    if pid != usize::MAX && path == "/bin/inputd" && unsafe { TASK_MANAGER.tasks[parent_slot].as_ref().is_some_and(|t| t.pid == 1) } {
        crate::drivers::input::authorize(pid as i32);
    }
    pid
}

fn sys_spawn_image(
    parent_slot: usize,
    buf: &[u8],
    stdin_fd: i32,
    stdout_fd: i32,
    stderr_fd: i32,
    argv: &[alloc::vec::Vec<u8>],
    envp: &[alloc::vec::Vec<u8>],
    requested_pgid: i32,
    foreground: bool,
) -> usize {
    use crate::smp::{KernelWork, trace_kernel_work};
    trace_kernel_work(KernelWork::SpawnSlot, 0);
    let slot_i8 = unsafe { TASK_MANAGER.get_free_slot() };
    if slot_i8 < 0 {
        println!("[spawn] No free task slot!");
        return usize::MAX;
    }
    let slot = slot_i8 as usize;
    let pid = unsafe { TASK_MANAGER.alloc_pid() };
    let (ppid, inherited_pgid, inherited_sid, inherited_cwd, inherited_tty, inherited_pty, inherited_umask) = unsafe {
        TASK_MANAGER
            .tasks
            .get(parent_slot)
            .and_then(|t| t.as_ref())
            .map(|p| (p.pid, p.pgid, p.sid, p.cwd.clone(), p.tty_id, p.pty_id, p.file_umask))
            .unwrap_or((0, pid, pid, "/".to_string(), -1, -1, 0o022))
    };
    let sid = if parent_slot == 0 || inherited_sid <= 0 {
        pid
    } else {
        inherited_sid
    };
    let inherited_group = if parent_slot == 0 || inherited_pgid <= 0 {
        pid
    } else {
        inherited_pgid
    };
    let pgid = match requested_pgid {
        -1 => inherited_group,
        0 => pid,
        requested if requested > 0 => {
            let exists_same_session = unsafe {
                TASK_MANAGER
                    .tasks
                    .iter()
                    .flatten()
                    .any(|t| t.pgid == requested && t.sid == sid)
            };
            if !exists_same_session {
                println!(
                    "[spawn] requested pgid {} does not exist in sid {}",
                    requested, sid
                );
                return usize::MAX;
            }
            requested
        }
        _ => return usize::MAX,
    };

    // Стек пользователя — высоко в user space, растёт вниз
    // Не зависит от base ELF
    const USER_STACK_TOP: u32 = 0xBFFF_F000;
    const USER_STACK_PAGES: u32 = 32; // 128 KiB
    // Heap — отдельный регион
    let heap_start = USER_HEAP_BASE;

    unsafe {
        asm!("cli");

        let mut task = Task::new_task();
        let kernel_pd_phys = crate::memory::paging::KERNEL_PD_PHYS;
        let pd_phys = task.page_dir_phys;

        // Kernel mappings в PD задачи
        trace_kernel_work(KernelWork::SpawnMappings, 0);
        copy_kernel_mappings(task.pd_mut(), pd_phys);

        // User stack
        for i in 0..USER_STACK_PAGES {
            trace_kernel_work(KernelWork::SpawnUserStack, i);
            let page = USER_STACK_TOP - (i + 1) * PAGE_SIZE as u32;
            task.pd_mut().alloc_and_map_user_page(page);
        }
        // Pre-map a generous user heap so bump-malloc does not fault after a few
        // format!/String allocations in the shell (was 8 pages = 32 KiB).
        // Also seed page_refcounts so a stray FREE cannot unmap these pages.
        const USER_HEAP_PAGES: u32 = 512; // 2 MiB
        for i in 0..USER_HEAP_PAGES {
            if i % 32 == 0 {
                trace_kernel_work(KernelWork::SpawnHeap, i);
            }
            let va = heap_start + i * PAGE_SIZE as u32;
            task.pd_mut().alloc_and_map_user_page(va);
            let _ = task.page_refcounts.inc(va);
        }

        // Переключаемся на PD задачи и грузим ELF по его p_vaddr
        // task.page_dir.switch();

        trace_kernel_work(KernelWork::SpawnElf, 0);
        let entry_point = match crate::elf::load_elf(buf, task.pd_mut()) {
            Ok(e) => e,
            Err(e) => {
                println!("[spawn] ELF load failed: {:?}", e);
                if kernel_pd_phys != 0 {
                    asm!("mov cr3, {}", in(reg) kernel_pd_phys);
                }
                return usize::MAX;
            }
        };

        // // Назад в kernel PD
        // if kernel_pd_phys != 0 {
        //     asm!("mov cr3, {}", in(reg) kernel_pd_phys);
        // }

        // Finish the child completely while it is still local. In particular,
        // inherit parent FDs before publishing the child into TASK_MANAGER so
        // install_child_fd() never aliases a mutable child borrow with a second
        // access to the global task table.
        let kernel_stack_top = task.stack_base + crate::multitasking::task::STACK_SIZE as u32;
        task.kernel_stack = kernel_stack_top;

        let state_ptr = (kernel_stack_top as usize
            - crate::multitasking::task::HEADROOM
            - core::mem::size_of::<CPUState>()) as *mut CPUState;
        task.cpu_state_ptr = state_ptr as u32;

        // argc/argv/envp on the initial user stack.
        trace_kernel_work(KernelWork::SpawnUserArgs, 0);
        let user_esp = setup_user_stack(task.pd(), USER_STACK_TOP, argv, envp);

        *state_ptr = CPUState {
            eax: 0,
            ebx: 0,
            ecx: 0,
            edx: 0,
            esi: 0,
            edi: 0,
            ebp: 0,
            eip: entry_point,
            cs: 0x1B,
            eflags: 0x202,
            esp: user_esp,
            ss: 0x23,
        };

        let child_pd_phys = task.page_dir_phys;
        task.pd_mut().entries[1023] = child_pd_phys
            | crate::memory::paging::PDEFlags::PRESENT
            | crate::memory::paging::PDEFlags::WRITABLE;

        task.running = true;
        task.state = TaskState::Runnable;
        task.heap_next = heap_start;
        task.mmap_next = 0x6000_0000;
        task.pid = pid;
        task.tid = pid;
        task.leader_slot = slot as i8;
        task.ppid = ppid;
        task.pgid = pgid;
        task.sid = sid;
        task.parent = parent_slot as i8;
        task.cwd = inherited_cwd;
        task.tty_id = inherited_tty;
        task.pty_id = inherited_pty;
        task.zombie = false;
        task.stopped = false;
        task.exit_code = 0;
        task.name = [0; 32];
        if let Some(arg0) = argv.first() {
            let raw = arg0.strip_suffix(&[0]).unwrap_or(arg0.as_slice());
            let base = raw.rsplit(|b| *b == b'/').next().unwrap_or(raw);
            let n = base.len().min(task.name.len() - 1);
            task.name[..n].copy_from_slice(&base[..n]);
        }
        task.pending_signals = 0;
        task.blocked_signals = 0;
        task.signal_handlers = [0; 32];
        task.file_umask = inherited_umask;

        trace_kernel_work(KernelWork::SpawnFds, 0);
        let mut fd_table = FileDescriptorTable::with_stdio();
        install_child_fd(
            parent_slot,
            &mut fd_table,
            0,
            stdin_fd,
            FileDescriptor::ConsoleIn,
        );
        install_child_fd(
            parent_slot,
            &mut fd_table,
            1,
            stdout_fd,
            FileDescriptor::ConsoleOut,
        );
        install_child_fd(
            parent_slot,
            &mut fd_table,
            2,
            stderr_fd,
            FileDescriptor::ConsoleOut,
        );
        // A terminal-facing spawn gets a concrete controlling PTY from any
        // inherited slave stdio endpoint. Keep it even if fd 0/1/2 are later
        // redirected so /dev/tty remains usable.
        task.pty_id = (0..3)
            .find_map(|fd| match fd_table.get(fd) {
                Some(FileDescriptor::Pty {
                    pty_id,
                    side: PtySide::Slave,
                }) => Some(*pty_id as i16),
                _ => None,
            })
            .unwrap_or(task.pty_id);
        if task.pty_id >= 0 {
            if let Some(tty_id) = crate::tty::pty_tty_id(task.pty_id as usize) {
                task.tty_id = tty_id as i16;
            }
        }
        task.fd_table = fd_table;

        // Publish only a fully initialized runnable task.
        trace_kernel_work(KernelWork::SpawnPublish, slot as u32);
        TASK_MANAGER.tasks[slot] = Some(task);
        TASK_MANAGER.task_count += 1;

        println!(
            "[spawn] OK pid={} slot={} pgid={} sid={} entry={:#x} stack={:#x} pd_phys={:#x} ppid={}",
            pid, slot, pgid, sid, entry_point, USER_STACK_TOP, child_pd_phys, ppid
        );

        // Only an explicitly foreground spawn may change a terminal's
        // foreground process group. Background jobs may share the PTY slave,
        // but must not steal the controlling TTY from their shell.
        if foreground {
            if TASK_MANAGER.tasks[slot]
                .as_ref()
                .is_some_and(|task| task.pty_id >= 0)
            {
                let pty_id = TASK_MANAGER.tasks[slot].as_ref().unwrap().pty_id as usize;
                if !crate::tty::set_foreground_pty(slot, pty_id, pgid) {
                    println!("[spawn] pty foreground handoff to pgid {} failed", pgid);
                }
            } else if parent_slot != 0 {
                if !crate::tty::set_foreground(parent_slot, pgid) {
                    println!("[spawn] tty foreground handoff to pgid {} failed", pgid);
                }
            }
        }

        trace_kernel_work(KernelWork::SpawnFinish, pid as u32);
        pid as usize
    }
}

use crate::drivers::wm::WindowListItem;
use crate::drivers::wm_flags::WindowFlags;
use crate::net::stack::NET_STACK;
use crate::print::klog_write_str;
use crate::time::sleep;
use crate::utils::flags::{FlagOp, Flags};
use crate::utils::rand_int;
use smoltcp::socket::tcp::ConnectError;
use smoltcp::socket::{tcp, udp};
use smoltcp::wire::{IpAddress, IpEndpoint, IpListenEndpoint, Ipv4Address, Ipv6Address};

pub fn sys_socket(current_slot: usize, domain: u16, ty: u16, protocol: u8) -> usize {
    // socket(2) has no EAGAIN contract. A dedicated network worker can own the
    // stack for one bounded (64-packet) pass; treating that brief contention as
    // a fatal allocation error made concurrent reqwest requests fail before
    // connect(). Control-plane creation therefore waits, while send/recv/poll
    // retain their nonblocking try_lock behaviour.
    let mut stack_guard = NET_STACK.lock();
    let stack = match stack_guard.as_mut() {
        Some(s) => s,
        None => return usize::MAX,
    };

    let (socket_id, handle) = match stack.create_socket(domain, ty, protocol) {
        Some(v) => v,
        None => return usize::MAX,
    };

    // один и тот же id в NET_STACK и SOCKET_TABLE
    {
        let mut table = SOCKET_TABLE.lock();
        if !table.insert_with_id(socket_id, domain, ty, protocol, current_slot) {
            stack.remove_handle(socket_id);
            return usize::MAX;
        }
    }

    unsafe {
        if let Some(ref mut current) = TASK_MANAGER.tasks[current_slot] {
            if let Some(fd) = current.fd_table.alloc_fd() {
                let desc = FileDescriptor::new_socket(socket_id);
                if current.fd_table.insert(fd, desc) {
                    return fd;
                }
            }
        }
    }

    // rollback
    {
        let mut table = SOCKET_TABLE.lock();
        table.free(socket_id);
    }
    stack.remove_handle(socket_id);
    usize::MAX
}

pub fn sys_socketpair(current_slot: usize, domain: u16, ty: u16, protocol: u8, out: *mut i32) -> usize {
    if out.is_null() { return EFAULT; }
    if domain != crate::net::types::AF_UNIX || ty != crate::net::types::SOCK_STREAM || protocol != 0 { return EOPNOTSUPP; }
    let Some(a_to_b) = pipe::pipe_create() else { return ENOMEM; };
    let Some(b_to_a) = pipe::pipe_create() else {
        pipe::pipe_close_reader(a_to_b); pipe::pipe_close_writer(a_to_b); return ENOMEM;
    };
    unsafe {
        let Some(task) = TASK_MANAGER.tasks.get_mut(current_slot).and_then(Option::as_mut) else { return ESRCH; };
        let Some(a) = task.fd_table.alloc_fd() else { return ENOMEM; };
        if !task.fd_table.insert(a, FileDescriptor::new_unix_socket(b_to_a, a_to_b)) { return ENOMEM; }
        let Some(b) = task.fd_table.alloc_fd() else {
            if let Some(closed) = task.fd_table.close(a) { close_descriptor(closed); }
            pipe::pipe_close_writer(a_to_b); pipe::pipe_close_reader(b_to_a); return ENOMEM;
        };
        if !task.fd_table.insert(b, FileDescriptor::new_unix_socket(a_to_b, b_to_a)) { return ENOMEM; }
        *out = a as i32; *out.add(1) = b as i32; 0
    }
}

const SOL_SOCKET:i32=1;const SO_REUSEADDR:i32=2;const SO_TYPE:i32=3;const SO_ERROR:i32=4;const SO_KEEPALIVE:i32=9;
fn socket_id_for_fd(current_slot:usize,fd:usize)->Result<usize,usize>{unsafe{TASK_MANAGER.tasks.get(current_slot).and_then(Option::as_ref).and_then(|t|t.fd_table.get(fd)).and_then(|d|match d{FileDescriptor::Socket{socket_id}=>Some(*socket_id),_=>None}).ok_or(EBADF)}}
pub fn sys_getsockopt(current_slot:usize,fd:usize,level:i32,opt:i32,value:*mut i32,len:*mut u32)->usize{
    if value.is_null()||len.is_null(){return EFAULT;}if level!=SOL_SOCKET{return EOPNOTSUPP;}let Ok(id)=socket_id_for_fd(current_slot,fd)else{return EBADF;};
    unsafe{if *len<core::mem::size_of::<i32>()as u32{return EINVAL;}}
    let mut table=SOCKET_TABLE.lock();let Some(socket)=table.get_mut(id)else{return EBADF;};
    let result=match opt{SO_REUSEADDR=>socket.reuse_addr as i32,SO_TYPE=>socket.ty as i32,SO_ERROR=>{let e=socket.pending_error;socket.pending_error=0;e},SO_KEEPALIVE=>socket.keep_alive as i32,_=>return EOPNOTSUPP};
    unsafe{*value=result;*len=core::mem::size_of::<i32>()as u32;}0
}
pub fn sys_setsockopt(current_slot:usize,fd:usize,level:i32,opt:i32,value:*const i32,len:usize)->usize{
    if value.is_null(){return EFAULT;}if level!=SOL_SOCKET{return EOPNOTSUPP;}if len<core::mem::size_of::<i32>(){return EINVAL;}let Ok(id)=socket_id_for_fd(current_slot,fd)else{return EBADF;};let enabled=unsafe{*value!=0};
    let mut table=SOCKET_TABLE.lock();let Some(socket)=table.get_mut(id)else{return EBADF;};match opt{SO_REUSEADDR=>socket.reuse_addr=enabled,SO_KEEPALIVE=>socket.keep_alive=enabled,_=>return EOPNOTSUPP};0
}

pub fn sys_bind(current_slot: usize, fd: usize, addr_ptr: *const u8, addrlen: usize) -> usize {
    println!(
        "current_slot: {}, fd: {} addr_ptr: {:x} addrlen: {}",
        current_slot, fd, addr_ptr as usize, addrlen
    );
    let (endpoint, unspecified)=match read_socket_endpoint(addr_ptr,addrlen){Ok(v)=>v,Err(e)=>return e};

    let socket_id = unsafe {
        match TASK_MANAGER.tasks[current_slot]
            .as_ref()
            .and_then(|t| t.fd_table.get(fd))
        {
            Some(FileDescriptor::Socket { socket_id }) => *socket_id,
            _ => return usize::MAX,
        }
    };

    let Some(mut stack_guard) = NET_STACK.try_lock() else {
        return BLOCK_AND_RESTART;
    };
    let stack = match stack_guard.as_mut() {
        Some(s) => s,
        None => return usize::MAX,
    };

    let (handle, is_tcp) = match stack.get_handle(socket_id) {
        Some(h) => h,
        None => return usize::MAX,
    };

    let port = endpoint.port;

    // smoltcp: 0.0.0.0 / UNSPECIFIED → addr: None (слушать на всех адресах).
    // Если передать IpEndpoint{0.0.0.0, port}, стек биндится
    // только на нулевой адрес и отвечает ICMP port unreachable
    // на пакеты к 10.0.2.15 — как в твоём pcap.
    let listen = if unspecified {
        IpListenEndpoint { addr: None, port }
    } else {
        IpListenEndpoint {
            addr: Some(endpoint.addr),
            port,
        }
    };

    let result = if is_tcp {
        let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
        socket.listen(listen).map_err(|_| ()).map(|_| ())
    } else {
        let socket = stack.sockets.get_mut::<udp::Socket>(handle);
        match socket.bind(listen) {
            Ok(()) => {
                println!("udp bind ok port={}", port);
                Ok(())
            }
            Err(e) => {
                println!("udp bind err: {:?} port={}", e, port);
                Err(())
            }
        }
    };

    // обновляем наше состояние
    if result.is_ok() {
        let mut table = SOCKET_TABLE.lock();
        if let Some(sock) = table.get_mut(socket_id) {
            sock.local_addr = Some(endpoint);
            sock.state = SocketState::Bound;
        }
    }

    if result.is_ok() { 0 } else { usize::MAX }
}

pub fn sys_listen(current_slot: usize, fd: usize, backlog: usize) -> usize {
    // Для smoltcp TCP listen уже делается в bind (socket.listen()).
    // Здесь просто меняем состояние.
    let socket_id = unsafe {
        match TASK_MANAGER.tasks[current_slot]
            .as_ref()
            .and_then(|t| t.fd_table.get(fd))
        {
            Some(FileDescriptor::Socket { socket_id }) => *socket_id,
            _ => return usize::MAX,
        }
    };

    let mut table = SOCKET_TABLE.lock();
    if let Some(sock) = table.get_mut(socket_id) {
        if sock.state != SocketState::Bound {
            return usize::MAX;
        }
        sock.backlog = backlog.min(128);
        sock.state = SocketState::Listening;
        return 0;
    }
    usize::MAX
}

fn read_socket_endpoint(addr:*const u8,len:usize)->Result<(IpEndpoint,bool),usize>{
    if addr.is_null()||len<2{return Err(EFAULT);}let family=unsafe{*(addr as *const u16)};
    match family{
        AF_INET=>{if len<core::mem::size_of::<SockAddrIn>(){return Err(EINVAL);}let a=unsafe{*(addr as *const SockAddrIn)};let ip=Ipv4Addr::from_bits(a.sin_addr.s_addr);Ok((IpEndpoint{addr:IpAddress::Ipv4(ip),port:u16::from_be(a.sin_port)},ip.is_unspecified()))}
        crate::net::types::AF_INET6=>{if len<core::mem::size_of::<crate::net::types::SockAddrIn6>(){return Err(EINVAL);}let a=unsafe{*(addr as *const crate::net::types::SockAddrIn6)};let ip=Ipv6Address::from_octets(a.sin6_addr);Ok((IpEndpoint{addr:IpAddress::Ipv6(ip),port:u16::from_be(a.sin6_port)},ip.is_unspecified()))}
        _=>Err(EAFNOSUPPORT)
    }
}
fn write_socket_endpoint(endpoint:IpEndpoint,out:*mut u8,len:*mut u32)->usize{
    if out.is_null()||len.is_null(){return EFAULT;}unsafe{match endpoint.addr{
        IpAddress::Ipv4(ip)=>{let value=SockAddrIn{sin_family:AF_INET,sin_port:endpoint.port.to_be(),sin_addr:crate::net::InAddr{s_addr:ip.to_bits()},sin_zero:[0;8]};let need=core::mem::size_of::<SockAddrIn>();let copy=(*len as usize).min(need);core::ptr::copy_nonoverlapping((&value as *const SockAddrIn).cast::<u8>(),out,copy);*len=need as u32;}
        IpAddress::Ipv6(ip)=>{let value=crate::net::types::SockAddrIn6{sin6_family:crate::net::types::AF_INET6,sin6_port:endpoint.port.to_be(),sin6_flowinfo:0,sin6_addr:ip.octets(),sin6_scope_id:0};let need=core::mem::size_of::<crate::net::types::SockAddrIn6>();let copy=(*len as usize).min(need);core::ptr::copy_nonoverlapping((&value as *const crate::net::types::SockAddrIn6).cast::<u8>(),out,copy);*len=need as u32;}
    }}0
}

pub fn sys_accept4(
    current_slot: usize,
    fd: usize,
    addr: *mut u8,
    addrlen: *mut u32,
    flags: u32,
) -> usize {
    const SOCK_NONBLOCK: u32 = crate::filesystem::file::O_NONBLOCK;

    if flags & !SOCK_NONBLOCK != 0 {
        return EINVAL;
    }
    if !addr.is_null() && addrlen.is_null() {
        return EFAULT;
    }

    let (listener_id, listener_nonblock, accepted_fd) = unsafe {
        let Some(ref mut current) = TASK_MANAGER.tasks[current_slot] else {
            return EBADF;
        };
        let listener_id = match current.fd_table.get(fd) {
            Some(FileDescriptor::Socket { socket_id }) => *socket_id,
            _ => return EBADF,
        };
        let Some(accepted_fd) = current.fd_table.alloc_fd() else {
            return ENOMEM;
        };
        (listener_id, current.fd_table.is_nonblock(fd), accepted_fd)
    };

    let (domain, ty, protocol) = {
        let table = SOCKET_TABLE.lock();
        let Some(listener) = table.get(listener_id) else {
            return EBADF;
        };
        if listener.state != SocketState::Listening || listener.ty != SOCK_STREAM {
            return EINVAL;
        }
        (listener.domain, listener.ty, listener.protocol)
    };

    loop {
        let accepted = {
            let Some(mut guard) = NET_STACK.try_lock() else {
                return BLOCK_AND_RESTART;
            };
            let Some(ref mut stack) = *guard else {
                return ENXIO;
            };
            stack.accept_tcp(listener_id)
        };

        if let Some((accepted_id, local_endpoint, remote_endpoint)) = accepted {
            {
                let mut table = SOCKET_TABLE.lock();
                if !table.insert_with_id(accepted_id, domain, ty, protocol, current_slot) {
                    drop(table);
                    crate::net::stack::defer_remove_handle(accepted_id);
                    return ENOMEM;
                }
                let socket = table.get_mut(accepted_id).unwrap();
                socket.local_addr = Some(local_endpoint);
                socket.peer_addr = Some(remote_endpoint);
                socket.state = SocketState::Connected;
            }

            let installed = unsafe {
                if let Some(ref mut current) = TASK_MANAGER.tasks[current_slot] {
                    if current
                        .fd_table
                        .insert(accepted_fd, FileDescriptor::new_socket(accepted_id))
                    {
                        if flags & SOCK_NONBLOCK != 0 {
                            let _ = current.fd_table.set_flags(accepted_fd, SOCK_NONBLOCK);
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };

            if !installed {
                crate::net::stack::defer_remove_handle(accepted_id);
                SOCKET_TABLE.lock().free(accepted_id);
                return ENOMEM;
            }

            if !addr.is_null() {
                let result=write_socket_endpoint(remote_endpoint,addr,addrlen);if result!=0{return result;}
            }

            return accepted_fd;
        }

        if listener_nonblock {
            return EAGAIN;
        }

        // Blocking accept: release all networking locks and sleep until the next
        // IRQ. The next iteration polls smoltcp again and re-checks the listener.
        return BLOCK_AND_RESTART;
    }
}

pub fn sys_connect(current_slot: usize, fd: usize, addr_ptr: *const u8, addrlen: usize) -> usize {
    let thread_slot = unsafe { TASK_MANAGER.get_current_slot() as usize };
    if addr_ptr.is_null() {
        return EFAULT;
    }
    let (endpoint, _)=match read_socket_endpoint(addr_ptr,addrlen){Ok(v)=>v,Err(e)=>return e};

    let (socket_id, nonblock) = unsafe {
        let Some(ref current) = TASK_MANAGER.tasks[current_slot] else {
            return EBADF;
        };
        let socket_id = match current.fd_table.get(fd) {
            Some(FileDescriptor::Socket { socket_id }) => *socket_id,
            _ => return EBADF,
        };
        (socket_id, current.fd_table.is_nonblock(fd))
    };

    // UDP connect only records the peer and binds an ephemeral local port.
    {
        let Some(mut guard) = NET_STACK.try_lock() else {
            return BLOCK_AND_RESTART;
        };
        let Some(ref mut stack) = *guard else {
            return ENXIO;
        };
        let (handle, is_tcp) = match stack.get_handle(socket_id) {
            Some(h) => h,
            None => return EBADF,
        };

        if !is_tcp {
            let socket = stack.sockets.get_mut::<udp::Socket>(handle);
            let listen = IpListenEndpoint {
                addr: None,
                port: alloc_ephemeral_port(),
            };
            if socket.bind(listen).is_err() {
                return EINVAL;
            }
            let mut table = SOCKET_TABLE.lock();
            if let Some(sock) = table.get_mut(socket_id) {
                sock.peer_addr = Some(endpoint);
                sock.state = SocketState::Connected;
            }
            return 0;
        }
    }

    // Start the TCP handshake exactly once. Mio/Tokio sockets are non-blocking,
    // so connect(2) must return -EINPROGRESS after SYN is queued and let poll()
    // report writability when smoltcp reaches ESTABLISHED.
    {
        let Some(mut guard) = NET_STACK.try_lock() else {
            return BLOCK_AND_RESTART;
        };
        let Some(ref mut stack) = *guard else {
            return ENXIO;
        };
        let (handle, is_tcp) = match stack.get_handle(socket_id) {
            Some(h) => h,
            None => return EBADF,
        };
        if !is_tcp {
            return EINVAL;
        }

        let state = stack.sockets.get::<tcp::Socket>(handle).state();
        if state == tcp::State::Established {
            let local_addr = stack.sockets.get::<tcp::Socket>(handle).local_endpoint();
            let mut table = SOCKET_TABLE.lock();
            if let Some(sock) = table.get_mut(socket_id) {
                sock.local_addr = local_addr;
                sock.peer_addr = Some(endpoint);
                sock.state = SocketState::Connected;
            }
            return 0;
        }
        if !matches!(state, tcp::State::Closed) {
            return if nonblock {
                EINPROGRESS
            } else {
                let deadline = unsafe {
                    TASK_MANAGER.tasks[thread_slot]
                        .as_ref()
                        .map_or(0, |t| t.connect_deadline_ms)
                };
                if deadline != 0 && crate::time::uptime_ms() >= deadline {
                    ETIMEDOUT
                } else {
                    BLOCK_AND_RESTART
                }
            };
        }
        // A restarted failed handshake must not start a new SYN transaction.
        if unsafe {
            TASK_MANAGER.tasks[thread_slot]
                .as_ref()
                .is_some_and(|t| t.connect_deadline_ms != 0)
        } {
            return ECONNREFUSED;
        }

        // Allocate a source port only when a brand-new TCP handshake is
        // actually started. Restarted blocking connect(2) calls and repeated
        // EINPROGRESS probes must not consume ports and perturb the next flow's
        // 4-tuple/RSS hash.
        let local = IpListenEndpoint {
            addr: None,
            port: alloc_ephemeral_port(),
        };
        let connect_result = {
            let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
            socket.connect(stack.iface.context(), endpoint, local)
        };
        match connect_result {
            Ok(()) => {}
            Err(smoltcp::socket::tcp::ConnectError::Unaddressable) => return EINVAL,
            Err(_) => return EINVAL,
        }

        let local_addr = stack.sockets.get::<tcp::Socket>(handle).local_endpoint();
        let mut table = SOCKET_TABLE.lock();
        if let Some(sock) = table.get_mut(socket_id) {
            sock.local_addr = local_addr;
            sock.peer_addr = Some(endpoint);
            sock.state = SocketState::Connecting;
        }
    }
    crate::drivers::net::request_poll();

    if nonblock {
        return EINPROGRESS;
    }

    // Blocking std::net::TcpStream::connect keeps the old synchronous behaviour.
    let start = crate::time::uptime_ms();
    unsafe {
        if let Some(t) = TASK_MANAGER.tasks[thread_slot].as_mut() {
            t.connect_deadline_ms = start.saturating_add(10_000);
        }
    }
    loop {
        {
            let Some(mut guard) = NET_STACK.try_lock() else {
                return BLOCK_AND_RESTART;
            };
            let Some(ref mut stack) = *guard else {
                return ENXIO;
            };
            let (handle, _) = match stack.get_handle(socket_id) {
                Some(h) => h,
                None => return EBADF,
            };
            let socket = stack.sockets.get::<tcp::Socket>(handle);
            match socket.state() {
                tcp::State::Established => {
                    let local_addr = socket.local_endpoint();
                    let mut table = SOCKET_TABLE.lock();
                    if let Some(sock) = table.get_mut(socket_id) {
                        sock.local_addr = local_addr;
                        sock.peer_addr = Some(endpoint);
                        sock.state = SocketState::Connected;
                    }
                    return 0;
                }
                tcp::State::Closed => return ECONNREFUSED,
                _ => {}
            }
        }

        if crate::time::uptime_ms().saturating_sub(start) >= 10_000 {
            return ETIMEDOUT;
        }
        return BLOCK_AND_RESTART;
    }
}

fn sys_socket_name(
    current_slot: usize,
    fd: usize,
    addr_ptr: *mut u8,
    addrlen_ptr: *mut u32,
    peer: bool,
) -> usize {
    if addr_ptr.is_null() || addrlen_ptr.is_null() {
        return usize::MAX;
    }

    let socket_id = unsafe {
        match TASK_MANAGER.tasks[current_slot]
            .as_ref()
            .and_then(|t| t.fd_table.get(fd))
        {
            Some(FileDescriptor::Socket { socket_id }) => *socket_id,
            _ => return usize::MAX,
        }
    };

    let socket_addr = {
        let table = SOCKET_TABLE.lock();
        let Some(socket) = table.get(socket_id) else {
            return usize::MAX;
        };
        if peer {
            socket.peer_addr
        } else {
            socket.local_addr
        }
    };

    let Some(socket_addr) = socket_addr else {
        return usize::MAX;
    };
    write_socket_endpoint(socket_addr,addr_ptr,addrlen_ptr)
}

pub fn sys_getsockname(
    current_slot: usize,
    fd: usize,
    addr_ptr: *mut u8,
    addrlen_ptr: *mut u32,
) -> usize {
    sys_socket_name(current_slot, fd, addr_ptr, addrlen_ptr, false)
}

pub fn sys_getpeername(
    current_slot: usize,
    fd: usize,
    addr_ptr: *mut u8,
    addrlen_ptr: *mut u32,
) -> usize {
    sys_socket_name(current_slot, fd, addr_ptr, addrlen_ptr, true)
}

pub fn sys_sendto(current_slot: usize, fd: usize, buf: *const u8, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    if buf.is_null() {
        return EFAULT;
    }

    let unix = unsafe { TASK_MANAGER.tasks.get(current_slot).and_then(Option::as_ref).and_then(|t| t.fd_table.get(fd).copied().map(|d| (d, t.fd_table.is_nonblock(fd)))) };
    if let Some((FileDescriptor::UnixSocket { write_pipe, .. }, nonblock)) = unix {
        let result = pipe::pipe_try_write(write_pipe, buf, len);
        return if result == usize::MAX { if nonblock { EAGAIN } else { BLOCK_AND_RESTART } } else if result == 0 { EPIPE } else { result };
    }

    let (socket_id, nonblock) = unsafe {
        let Some(ref current) = TASK_MANAGER.tasks[current_slot] else {
            return EBADF;
        };
        let socket_id = match current.fd_table.get(fd) {
            Some(FileDescriptor::Socket { socket_id }) => *socket_id,
            _ => return EBADF,
        };
        (socket_id, current.fd_table.is_nonblock(fd))
    };
    let data = unsafe { core::slice::from_raw_parts(buf, len) };

    loop {
        // Syscalls enter through an interrupt gate with IF=0. Never spin on
        // NET_STACK here: a contended blocking lock would freeze IRQ delivery
        // on this CPU (keyboard/mouse included). Nonblocking Tokio sockets must
        // report WouldBlock; blocking sockets sleep and restart instead.
        let Some(mut stack_guard) = NET_STACK.try_lock() else {
            return if nonblock { EAGAIN } else { BLOCK_AND_RESTART };
        };
        let Some(ref mut stack) = *stack_guard else {
            return ENXIO;
        };

        let (handle, is_tcp) = match stack.get_handle(socket_id) {
            Some(h) => h,
            None => return EBADF,
        };

        if is_tcp {
            let result = {
                let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
                if !socket.may_send() {
                    Some(EPIPE)
                } else if !socket.can_send() {
                    None
                } else {
                    match socket.send_slice(data) {
                        Ok(n) if n > 0 => Some(n),
                        Ok(_) => None,
                        Err(_) => Some(EPIPE),
                    }
                }
            };

            if let Some(result) = result {
                drop(stack_guard);
                crate::drivers::net::request_poll();
                return result;
            }
        } else {
            let peer = {
                let table = SOCKET_TABLE.lock();
                table.get(socket_id).and_then(|s| s.peer_addr)
            };
            let Some(peer) = peer else {
                return EINVAL;
            };
            let socket = stack.sockets.get_mut::<udp::Socket>(handle);
            match socket.send_slice(data, peer) {
                Ok(()) => {
                    drop(stack_guard);
                    crate::drivers::net::request_poll();
                    return len;
                }
                Err(_) => {}
            }
        }

        drop(stack_guard);
        if nonblock {
            return EAGAIN;
        }
        return BLOCK_AND_RESTART;
    }
}

pub fn sys_recvfrom(current_slot: usize, fd: usize, buf: *mut u8, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    if buf.is_null() {
        return EFAULT;
    }

    let unix = unsafe { TASK_MANAGER.tasks.get(current_slot).and_then(Option::as_ref).and_then(|t| t.fd_table.get(fd).copied().map(|d| (d, t.fd_table.is_nonblock(fd)))) };
    if let Some((FileDescriptor::UnixSocket { read_pipe, .. }, nonblock)) = unix {
        let result = pipe::pipe_try_read(read_pipe, buf, len);
        return if result == usize::MAX { if nonblock { EAGAIN } else { BLOCK_AND_RESTART } } else { result };
    }

    let (socket_id, nonblock) = unsafe {
        let Some(ref current) = TASK_MANAGER.tasks[current_slot] else {
            return EBADF;
        };
        let socket_id = match current.fd_table.get(fd) {
            Some(FileDescriptor::Socket { socket_id }) => *socket_id,
            _ => return EBADF,
        };
        (socket_id, current.fd_table.is_nonblock(fd))
    };
    let user_buf = unsafe { core::slice::from_raw_parts_mut(buf, len) };

    if SOCKET_TABLE
        .lock()
        .get(socket_id)
        .is_some_and(|socket| socket.read_shutdown)
    {
        return 0;
    }

    loop {
        // See sys_sendto(): network I/O from an int 0x80 syscall must never
        // spin on the global stack lock while IF is cleared.
        let Some(mut stack_guard) = NET_STACK.try_lock() else {
            return if nonblock { EAGAIN } else { BLOCK_AND_RESTART };
        };
        let Some(ref mut stack) = *stack_guard else {
            return ENXIO;
        };

        let (handle, is_tcp) = match stack.get_handle(socket_id) {
            Some(h) => h,
            None => return EBADF,
        };

        if is_tcp {
            let result = {
                let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
                if socket.can_recv() {
                    match socket.recv_slice(user_buf) {
                        Ok(n) => Some(n),
                        Err(smoltcp::socket::tcp::RecvError::Finished) => Some(0),
                        Err(_) => Some(EPIPE),
                    }
                } else if !socket.may_recv() {
                    Some(0)
                } else {
                    None
                }
            };

            if let Some(result) = result {
                drop(stack_guard);
                crate::drivers::net::request_poll();
                return result;
            }
        } else {
            let result = {
                let socket = stack.sockets.get_mut::<udp::Socket>(handle);
                if !socket.can_recv() {
                    None
                } else {
                    match socket.recv_slice(user_buf) {
                        Ok((size, ep)) => Some(Ok((size, ep.endpoint))),
                        Err(smoltcp::socket::udp::RecvError::Truncated) => Some(Err(0usize)),
                        Err(_) => Some(Err(EAGAIN)),
                    }
                }
            };

            if let Some(result) = result {
                match result {
                    Ok((size, endpoint)) => {
                        let mut table = SOCKET_TABLE.lock();
                        if let Some(sock) = table.get_mut(socket_id) {
                            sock.peer_addr = Some(endpoint);
                        }
                        drop(table);
                        drop(stack_guard);
                        crate::drivers::net::request_poll();
                        return size;
                    }
                    Err(code) => return code,
                }
            }
        }

        drop(stack_guard);
        if nonblock {
            return EAGAIN;
        }
        return BLOCK_AND_RESTART;
    }
}

pub fn sys_shutdown(current_slot: usize, fd: usize, how: u32) -> usize {
    if how > 2 {
        return EINVAL;
    }

    let socket_id = unsafe {
        let Some(ref current) = TASK_MANAGER.tasks[current_slot] else {
            return EBADF;
        };
        match current.fd_table.get(fd) {
            Some(FileDescriptor::Socket { socket_id }) => *socket_id,
            _ => return EBADF,
        }
    };

    let Some(mut stack_guard) = NET_STACK.try_lock() else {
        return BLOCK_AND_RESTART;
    };
    let Some(ref mut stack) = *stack_guard else {
        return ENXIO;
    };
    let Some((handle, is_tcp)) = stack.get_handle(socket_id) else {
        return EBADF;
    };
    if !is_tcp {
        return EOPNOTSUPP;
    }

    if how == 0 || how == 2 {
        let mut table = SOCKET_TABLE.lock();
        let Some(socket) = table.get_mut(socket_id) else {
            return EBADF;
        };
        socket.read_shutdown = true;
    }
    if how == 1 || how == 2 {
        stack.sockets.get_mut::<tcp::Socket>(handle).close();
    }

    drop(stack_guard);
    crate::drivers::net::request_poll();
    0
}

// ====================== WINDOW MANAGER ======================

#[repr(C)]
pub struct WmCreateArgs {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    title: *const u8,
    flags: *const u8,
}

pub fn sys_wm_create(current_slot: usize, args: *const WmCreateArgs) -> usize {
    if args.is_null() {
        return usize::MAX;
    }
    let a = unsafe { &*args };
    let title = if a.title.is_null() {
        ""
    } else {
        unsafe { CStr::from_ptr(a.title as *const i8).to_str().unwrap_or("") }
    };
    let flags = if !a.flags.is_null() {
        unsafe {
            let atomic_ptr = a.flags as *const AtomicU8;
            WindowFlags::from_base((*atomic_ptr).load(Ordering::Relaxed))
        }
    } else {
        WindowFlags::new()
    };
    match crate::drivers::wm::create_window(a.x, a.y, a.w, a.h, title, flags, current_slot as i8) {
        Some(id) => id as usize,
        None => usize::MAX,
    }
}

pub fn sys_wm_destroy(id: u32) -> usize {
    if crate::drivers::wm::destroy_window(id) {
        0
    } else {
        usize::MAX
    }
}

pub fn sys_wm_move(id: u32, x: i32, y: i32) -> usize {
    if crate::drivers::wm::move_window(id, x, y) {
        0
    } else {
        usize::MAX
    }
}

pub fn sys_wm_info(id: u32, out: *mut crate::drivers::wm::WindowInfo) -> usize {
    if out.is_null() {
        return usize::MAX;
    }
    match crate::drivers::wm::window_info(id) {
        Some(info) => {
            unsafe { *out = info };
            0
        }
        None => usize::MAX,
    }
}

pub fn sys_wm_flip(id: u32, pixels: *const u8, len: usize) -> usize {
    if crate::drivers::wm::flip(id, pixels, len) {
        0
    } else {
        usize::MAX
    }
}

pub fn sys_wm_map_shared(
    current_slot: usize,
    id: u32,
    out: *mut crate::drivers::wm::WmSharedInfo,
) -> usize {
    if out.is_null() {
        return usize::MAX;
    }
    match crate::drivers::wm::map_shared_surfaces(id, current_slot) {
        Some(info) => {
            unsafe { *out = info };
            0
        }
        None => usize::MAX,
    }
}

pub fn sys_wm_present_shared(
    current_slot: usize,
    id: u32,
    buffer_index: usize,
    dirty: *const crate::drivers::wm::WmDirtyRect,
) -> usize {
    let dirty = if dirty.is_null() {
        None
    } else {
        Some(unsafe { core::ptr::read_unaligned(dirty) })
    };
    if crate::drivers::wm::present_shared(id, current_slot, buffer_index, dirty) {
        0
    } else {
        usize::MAX
    }
}

pub fn sys_wm_focus(id: u32) -> usize {
    if crate::drivers::wm::focus_window(id) {
        0
    } else {
        usize::MAX
    }
}

pub fn sys_wm_screen(out: *mut u32) -> usize {
    if out.is_null() {
        return usize::MAX;
    }
    let (w, h) = crate::drivers::wm::screen_size();
    unsafe {
        *out = w;
        *out.add(1) = h;
    }
    0
}

pub fn sys_mouse_state(out: *mut crate::drivers::mouse::MouseState) -> usize {
    if out.is_null() {
        return usize::MAX;
    }
    unsafe {
        *out = crate::drivers::mouse::state();
    }
    0
}

pub fn sys_wm_poll(id: u32, out: *mut crate::drivers::wm::WmEvent, max: usize) -> usize {
    crate::drivers::wm::poll_events(id, out, max.min(32))
}

pub fn sys_wm_window_list(out: *mut WindowListItem, max: usize) -> usize {
    crate::drivers::wm::window_list(out, max)
}

/// Compact PCI device record for userspace (`lspci`). Must match libfelix.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PciInfoUser {
    bus: u8,
    device: u8,
    function: u8,
    _pad: u8,
    vendor_id: u16,
    device_id: u16,
    class_code: u8,
    subclass: u8,
    prog_if: u8,
    interrupt_line: u8,
}

/// `buf` may be null with `max == 0` to query the number of devices only.
pub fn sys_pci_list(buf: *mut PciInfoUser, max: usize) -> usize {
    let devices = crate::pci::enumerate();
    let n = devices.len();
    if max == 0 || buf.is_null() {
        return n;
    }
    let write_n = n.min(max);
    for (i, d) in devices.iter().take(write_n).enumerate() {
        unsafe {
            *buf.add(i) = PciInfoUser {
                bus: d.bus,
                device: d.device,
                function: d.function,
                _pad: 0,
                vendor_id: d.vendor_id,
                device_id: d.device_id,
                class_code: d.class_code,
                subclass: d.subclass,
                prog_if: d.prog_if,
                interrupt_line: d.interrupt_line,
            };
        }
    }
    write_n
}

const IFCFG_GET: u32 = 0;
const IFCFG_STATIC: u32 = 1;
const IFCFG_DHCP: u32 = 2;

pub fn sys_ifconfig(cmd: u32, buf: *mut crate::net::stack::IfConfigUser) -> usize {
    use crate::net::stack::{ifconfig_dhcp, ifconfig_get, ifconfig_static};
    use smoltcp::wire::Ipv4Address;

    fn ip4(v: u32) -> Ipv4Address {
        let o = v.to_be_bytes();
        Ipv4Address::new(o[0], o[1], o[2], o[3])
    }

    match cmd {
        IFCFG_GET => {
            let Some(info) = ifconfig_get() else {
                return usize::MAX;
            };
            if buf.is_null() {
                return usize::MAX;
            }
            unsafe {
                *buf = info;
            }
            0
        }
        IFCFG_STATIC => {
            if buf.is_null() {
                return usize::MAX;
            }
            let cfg = unsafe { *buf };
            let ip = ip4(cfg.ip);
            let gw = if cfg.gateway == 0 {
                None
            } else {
                Some(ip4(cfg.gateway))
            };
            let dns = if cfg.dns == 0 {
                None
            } else {
                Some(ip4(cfg.dns))
            };
            match ifconfig_static(ip, cfg.prefix as u8, gw, dns) {
                Ok(()) => 0,
                Err(_) => usize::MAX,
            }
        }
        IFCFG_DHCP => match ifconfig_dhcp() {
            Ok(()) => 0,
            Err(_) => usize::MAX,
        },
        _ => usize::MAX,
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FbInfoUser {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub bpp: u32,
    pub virt: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FbBlit {
    pub src: *const u32,
    pub stride: u32,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

pub fn sys_fb_info(out: *mut FbInfoUser) -> usize {
    if out.is_null() {
        return usize::MAX;
    }
    let guard = crate::drivers::framebuffer::FRAMEBUFFER.lock();
    let Some(fb) = guard.as_ref() else {
        return usize::MAX;
    };
    unsafe {
        *out = FbInfoUser {
            width: fb.info.width as u32,
            height: fb.info.height as u32,
            pitch: fb.info.pitch as u32,
            bpp: fb.info.bpp as u32,
            virt: fb.virt_base,
        };
    }
    0
}

pub fn sys_fb_blit(arg: *const FbBlit) -> usize {
    if arg.is_null() {
        return usize::MAX;
    }
    let blit = unsafe { *arg };
    if blit.src.is_null() || blit.w == 0 || blit.h == 0 {
        return usize::MAX;
    }
    let guard = crate::drivers::framebuffer::FRAMEBUFFER.lock();
    let Some(fb) = guard.as_ref() else {
        return usize::MAX;
    };
    let fb_w = fb.info.width as u32;
    let fb_h = fb.info.height as u32;
    if blit.x >= fb_w || blit.y >= fb_h {
        return 0;
    }
    let w = blit.w.min(fb_w - blit.x);
    let h = blit.h.min(fb_h - blit.y);
    if blit.stride < w {
        return usize::MAX;
    }
    let bpp = ((fb.info.bpp as u32 + 7) / 8) as usize;
    let pitch = fb.info.pitch as usize;
    let dst_base = fb.virt_base as *mut u8;
    unsafe {
        for row in 0..h {
            let src = blit.src.add(((row) * blit.stride) as usize);
            let dst = dst_base.add(((blit.y + row) as usize) * pitch + (blit.x as usize) * bpp);
            if bpp == 4 {
                core::ptr::copy_nonoverlapping(src as *const u8, dst, (w as usize) * 4);
            } else {
                for col in 0..w {
                    let px = *src.add(col as usize);
                    let p = dst.add((col as usize) * bpp);
                    *p = (px & 0xFF) as u8;
                    if bpp > 1 {
                        *p.add(1) = ((px >> 8) & 0xFF) as u8;
                    }
                    if bpp > 2 {
                        *p.add(2) = ((px >> 16) & 0xFF) as u8;
                    }
                }
            }
        }
    }
    0
}
