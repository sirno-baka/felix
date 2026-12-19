//! Host tests of the exact allocation-free cores used by the kernel.
#[path = "../kernel/src/memory/frame_pool.rs"]
mod frame_pool;
#[path = "../kernel/src/memory/heap.rs"]
mod heap;
use frame_pool::FramePool;
use heap::Heap;
use std::alloc::{Layout, alloc_zeroed, dealloc};

#[test]
fn frames_reservations_alignment_limits_and_ownership() {
    let mut pool = FramePool::new();
    pool.init(28 * 256, 64 * 256 - 32);
    pool.reserve_boot(40 * 256, 44 * 256);
    let available = pool.free_pages();
    let dma = pool.alloc(17, 16, 32 * 256, false).unwrap();
    assert_eq!(dma % 16, 0);
    assert!(dma + 17 <= 32 * 256);
    let h = pool.alloc(512, 1, u32::MAX, true).unwrap();
    assert!(pool.overlaps_heap(h, h + 512));
    pool.release(h, 512, false); // wrong owner must not release heap pages
    assert_eq!(pool.heap_pages(), 512);
    pool.release(h, 512, true);
    pool.release(h, 512, true); // duplicate free
    pool.release(dma, 17, false);
    pool.release(0, 28 * 256, false); // bootstrap is never eligible
    pool.release(40 * 256, 4 * 256, false); // neither is the disk
    assert_eq!(pool.free_pages(), available);
    assert_eq!(pool.heap_pages(), 0);
    let mut used = std::collections::HashSet::new();
    while let Some(page) = pool.alloc(1, 1, u32::MAX, false) {
        assert!(used.insert(page));
        assert!(!(40 * 256..44 * 256).contains(&page));
        assert!((28 * 256..64 * 256 - 32).contains(&page));
    }
    assert_eq!(used.len(), available as usize);
    assert_eq!(pool.free_pages(), 0);
    assert!(pool.alloc(1, 3, u32::MAX, false).is_none());
    for page in used {
        pool.release(page, 1, false);
    }
    assert_eq!(pool.free_pages(), available);
}

struct Arena {
    ptr: *mut u8,
    layout: Layout,
    pool: FramePool,
    heap: Heap,
}
impl Arena {
    fn new(pages: usize) -> Self {
        let layout = Layout::from_size_align(pages * 4096, 1024 * 1024).unwrap();
        let ptr = unsafe { alloc_zeroed(layout) };
        assert!(!ptr.is_null());
        let mut pool = FramePool::new();
        pool.init(1, pages as u32);
        let mut heap = Heap::new();
        unsafe {
            heap.add(ptr as usize, 4096);
        }
        Self {
            ptr,
            layout,
            pool,
            heap,
        }
    }
    unsafe fn alloc(&mut self, layout: Layout) -> *mut u8 {
        let base = self.ptr as usize;
        let pool = &mut self.pool;
        self.heap.alloc(layout, |pages, align| {
            pool.alloc(pages as u32, align as u32, u32::MAX, true)
                .map(|p| base + p as usize * 4096)
        })
    }
    unsafe fn free(&mut self, ptr: *mut u8, layout: Layout) {
        let base = self.ptr as usize;
        let pool = &mut self.pool;
        self.heap
            .dealloc(ptr, layout, base + 4096, |address, pages| {
                pool.release(((address - base) / 4096) as u32, pages as u32, true)
            });
    }
}
impl Drop for Arena {
    fn drop(&mut self) {
        unsafe {
            dealloc(self.ptr, self.layout);
        }
    }
}

#[test]
fn heap_growth_exact_fallback_alignment_and_reclaim() {
    let mut a = Arena::new(16); // too small for the preferred 64-page grow batch
    unsafe {
        let layout = Layout::from_size_align(8193, 8192).unwrap();
        let p = a.alloc(layout);
        assert!(!p.is_null());
        assert_eq!(p as usize % 8192, 0);
        assert!(a.pool.heap_pages() > 0);
        std::ptr::write_bytes(p, 0xa5, layout.size());
        a.free(p, layout);
        assert_eq!(a.pool.heap_pages(), 0);
        assert_eq!(a.pool.free_pages(), 15);
        let too_big = Layout::from_size_align(1024 * 1024, 16).unwrap();
        assert!(a.alloc(too_big).is_null());
        assert_eq!(a.pool.free_pages(), 15);
    }
}

#[test]
fn fragmented_heap_preserves_live_objects_and_returns_all_dynamic_pages() {
    let mut a = Arena::new(1024);
    let mut live = Vec::new();
    let mut rng = 719u32;
    for step in 0..12000 {
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        if !live.is_empty() && (rng & 3 == 0 || live.len() > 120) {
            let (p, layout, byte): (*mut u8, Layout, u8) =
                live.swap_remove(rng as usize % live.len());
            unsafe {
                assert!(
                    std::slice::from_raw_parts(p, layout.size())
                        .iter()
                        .all(|&b| b == byte)
                );
                a.free(p, layout);
            }
        } else {
            let layout =
                Layout::from_size_align((rng as usize % 16384) + 1, 1 << ((rng >> 20) % 15))
                    .unwrap();
            unsafe {
                let p = a.alloc(layout);
                if !p.is_null() {
                    assert_eq!(p as usize % layout.align(), 0);
                    let byte = (step % 251) as u8;
                    std::ptr::write_bytes(p, byte, layout.size());
                    live.push((p, layout, byte));
                }
            }
        }
    }
    for (p, layout, byte) in live {
        unsafe {
            assert!(
                std::slice::from_raw_parts(p, layout.size())
                    .iter()
                    .all(|&b| b == byte)
            );
            a.free(p, layout);
        }
    }
    assert_eq!(a.pool.heap_pages(), 0);
    assert_eq!(a.pool.free_pages(), 1023);
}
