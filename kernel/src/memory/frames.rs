//! Independent IRQ-safe leaf lock. Never acquire PAGING or call an allocator
//! while holding POOL. Heap growth can therefore run while PAGING is held.
use super::frame_pool::FramePool;
use interrupt_sync::InterruptSpinMutex;

static POOL: InterruptSpinMutex<FramePool> = InterruptSpinMutex::new(FramePool::new());

pub fn init(first: u32, limit: u32, ramdisk: Option<(u32, u32)>) {
    let mut pool = POOL.lock();
    pool.init(first, limit);
    if let Some((start, end)) = ramdisk {
        pool.reserve_boot(start, end);
    }
}

pub fn alloc(pages: u32, align: u32, max: u32, heap: bool) -> Option<u32> {
    POOL.lock().alloc(pages, align, max, heap)
}
pub fn release(first: u32, pages: u32, heap: bool) {
    POOL.lock().release(first, pages, heap);
}
pub fn free_pages() -> u32 {
    POOL.lock().free_pages()
}
pub fn heap_pages() -> u32 {
    POOL.lock().heap_pages()
}
pub fn overlaps_heap(start: u64, size: u64) -> bool {
    let end = start.saturating_add(size).saturating_add(4095) / 4096;
    if start / 4096 >= super::frame_pool::MAX_FRAMES as u64 {
        return false;
    }
    POOL.lock().overlaps_heap(
        (start / 4096) as u32,
        end.min(super::frame_pool::MAX_FRAMES as u64) as u32,
    )
}
