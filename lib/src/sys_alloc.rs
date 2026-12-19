//! Native Rust applications use the same SDK heap as std and C.
use crate::abi;
use core::alloc::{GlobalAlloc, Layout};
pub struct SyscallAllocator;
unsafe impl GlobalAlloc for SyscallAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        abi::felix_rt_alloc(layout.size(), layout.align())
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        abi::felix_rt_zeroed(layout.size(), layout.align())
    }
    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        abi::felix_rt_free(ptr)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        abi::felix_rt_realloc(ptr, size, layout.align())
    }
}
#[global_allocator]
static ALLOCATOR: SyscallAllocator = SyscallAllocator;
