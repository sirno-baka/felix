//! Allocation-free physical page ownership. No callbacks, logging, or heap use:
//! callers may hold PAGING, the heap lock, or the resource registry lock.
pub const MAX_FRAMES: u32 = 1024 * 1024 * 1024 / 4096;
const WORDS: usize = MAX_FRAMES as usize / 32;

pub struct FramePool {
    free: [u32; WORDS],
    eligible: [u32; WORDS],
    heap: [u32; WORDS],
    limit: u32,
    hint: u32,
    count: u32,
    heap_count: u32,
}

impl FramePool {
    pub const fn new() -> Self {
        Self {
            free: [0; WORDS],
            eligible: [0; WORDS],
            heap: [0; WORDS],
            limit: 0,
            hint: 0,
            count: 0,
            heap_count: 0,
        }
    }

    pub fn init(&mut self, first: u32, limit: u32) {
        self.free.fill(0);
        self.eligible.fill(0);
        self.heap.fill(0);
        self.limit = limit.min(MAX_FRAMES);
        self.hint = first.min(self.limit);
        self.count = 0;
        self.heap_count = 0;
        for page in first..self.limit {
            Self::set(&mut self.free, page, true);
            Self::set(&mut self.eligible, page, true);
            self.count += 1;
        }
    }

    fn get(bits: &[u32; WORDS], page: u32) -> bool {
        bits[page as usize / 32] & (1 << (page % 32)) != 0
    }
    fn set(bits: &mut [u32; WORDS], page: u32, value: bool) {
        let mask = 1 << (page % 32);
        if value {
            bits[page as usize / 32] |= mask;
        } else {
            bits[page as usize / 32] &= !mask;
        }
    }

    /// Only for boot reservations, before any allocations are published.
    pub fn reserve_boot(&mut self, first: u32, end: u32) {
        for page in first..end.min(self.limit) {
            if Self::get(&self.free, page) {
                self.count -= 1;
            }
            Self::set(&mut self.free, page, false);
            Self::set(&mut self.eligible, page, false);
        }
    }

    fn find_run(&self, begin: u32, end: u32, pages: u32, align: u32) -> Option<u32> {
        let mut first = begin.checked_add(align - 1)? & !(align - 1);
        while first.checked_add(pages)? <= end {
            let mut page = first;
            while page < first + pages && Self::get(&self.free, page) {
                page += 1;
            }
            if page == first + pages {
                return Some(first);
            }
            first = page.checked_add(align)? & !(align - 1);
        }
        None
    }

    pub fn alloc(&mut self, pages: u32, align: u32, max: u32, heap: bool) -> Option<u32> {
        if pages == 0 || !align.is_power_of_two() || pages > self.count {
            return None;
        }
        let end = self.limit.min(max);
        let first = self
            .find_run(self.hint.min(end), end, pages, align)
            .or_else(|| self.find_run(0, end, pages, align))?;
        for page in first..first + pages {
            Self::set(&mut self.free, page, false);
            Self::set(&mut self.heap, page, heap);
        }
        self.count -= pages;
        if heap {
            self.heap_count += pages;
        }
        self.hint = first + pages;
        Some(first)
    }

    pub fn release(&mut self, first: u32, pages: u32, heap: bool) {
        let Some(end) = first.checked_add(pages) else {
            return;
        };
        if end > self.limit {
            return;
        }
        for page in first..end {
            if !Self::get(&self.eligible, page)
                || Self::get(&self.free, page)
                || Self::get(&self.heap, page) != heap
            {
                continue;
            }
            Self::set(&mut self.free, page, true);
            Self::set(&mut self.heap, page, false);
            self.count += 1;
            if heap {
                self.heap_count -= 1;
            }
            self.hint = self.hint.min(page);
        }
    }

    pub fn free_pages(&self) -> u32 {
        self.count
    }
    pub fn heap_pages(&self) -> u32 {
        self.heap_count
    }
    pub fn overlaps_heap(&self, first: u32, end: u32) -> bool {
        (first..end.min(self.limit)).any(|page| Self::get(&self.heap, page))
    }
}
