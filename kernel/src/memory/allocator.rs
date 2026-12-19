use super::{frames, heap::Heap, paging::KERNEL_OFFSET};
use core::alloc::{GlobalAlloc, Layout};
use interrupt_sync::InterruptSpinMutex;

// Keep the boot stack/guard and kernel addresses stable. Only this small arena
// is reserved; everything beyond it is shared with userspace and DMA.
pub const BOOTSTRAP_START: u32 = 0x0180_0000;
pub const BOOTSTRAP_END: u32 = 0x01C0_0000;

struct State {
    heap: Heap,
    initialized: bool,
}
pub struct Allocator {
    state: InterruptSpinMutex<State>,
}

impl Allocator {
    pub const fn new() -> Self {
        Self {
            state: InterruptSpinMutex::new(State {
                heap: Heap::new(),
                initialized: false,
            }),
        }
    }
}

unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let mut state = self.state.lock();
        if !state.initialized {
            state.heap.add(
                (KERNEL_OFFSET + BOOTSTRAP_START) as usize,
                (BOOTSTRAP_END - BOOTSTRAP_START) as usize,
            );
            state.initialized = true;
        }
        state.heap.alloc(layout, |pages, align| {
            let pages = u32::try_from(pages).ok()?;
            let align = u32::try_from(align).ok()?;
            frames::alloc(pages, align, u32::MAX, true)
                .map(|page| (KERNEL_OFFSET + page * 4096) as usize)
        })
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ptr.is_null() {
            return;
        }
        self.state.lock().heap.dealloc(
            ptr,
            layout,
            (KERNEL_OFFSET + BOOTSTRAP_END) as usize,
            |base, pages| {
                frames::release((base as u32 - KERNEL_OFFSET) / 4096, pages as u32, true);
            },
        );
    }
}

#[global_allocator]
pub(crate) static ALLOCATOR: Allocator = Allocator::new();

/// Exercise the real 32-bit allocator, mappings, IRQ guards and lock ordering.
/// Opt-in regression test only; normal boot does not perform this allocation.
#[cfg(feature = "memory-selftest")]
pub fn selftest() {
    unsafe {
        let _paging = super::paging::PAGING.lock();
        let free = frames::free_pages();
        let heap = frames::heap_pages();
        let layout = Layout::from_size_align(17 * 1024 * 1024, 64 * 1024).unwrap();
        let ptr = ALLOCATOR.alloc(layout);
        assert!(!ptr.is_null(), "memory selftest: heap growth failed");
        assert_eq!(ptr as usize % layout.align(), 0);
        for offset in (0..layout.size()).step_by(4096) {
            core::ptr::write_volatile(ptr.add(offset), (offset / 4096 % 251) as u8);
        }
        for offset in (0..layout.size()).step_by(4096) {
            assert_eq!(
                core::ptr::read_volatile(ptr.add(offset)),
                (offset / 4096 % 251) as u8
            );
        }
        assert!(frames::heap_pages() > heap);
        ALLOCATOR.dealloc(ptr, layout);
        assert_eq!(frames::heap_pages(), heap);
        assert_eq!(frames::free_pages(), free);
    }
    crate::println!("[mem-test] PASS: 17 MiB heap growth, alignment, reclaim with PAGING locked");
}
