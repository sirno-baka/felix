//! Intrusive heap over a bootstrap arena and page runs supplied by a leaf
//! frame allocator. All metadata lives in free memory, never in a Vec.
use core::alloc::Layout;
use core::ptr::null_mut;

#[repr(C)]
struct Block {
    size: usize,
    next: *mut Block,
}

pub struct Heap {
    head: *mut Block,
}
unsafe impl Send for Heap {}

impl Heap {
    pub const fn new() -> Self {
        Self { head: null_mut() }
    }
    fn align_up(value: usize, align: usize) -> Option<usize> {
        Some(value.checked_add(align - 1)? & !(align - 1))
    }
    fn layout(layout: Layout) -> Option<(usize, usize)> {
        let unit = core::mem::size_of::<Block>();
        Some((
            Self::align_up(layout.size().max(unit), unit)?,
            layout.align().max(unit),
        ))
    }

    /// Caller owns this entire range and serializes all access to the heap.
    pub unsafe fn add(&mut self, address: usize, size: usize) {
        let block = address as *mut Block;
        let mut link = &mut self.head as *mut *mut Block;
        let mut previous: *mut Block = null_mut();
        while !(*link).is_null() && (*link as usize) < address {
            previous = *link;
            link = &mut (**link).next;
        }
        (*block).size = size;
        (*block).next = *link;
        *link = block;
        let next = (*block).next;
        if !next.is_null() && address + size == next as usize {
            (*block).size += (*next).size;
            (*block).next = (*next).next;
        }
        if !previous.is_null() && previous as usize + (*previous).size == address {
            (*previous).size += (*block).size;
            (*previous).next = (*block).next;
        }
    }

    unsafe fn take(&mut self, size: usize, align: usize) -> Option<*mut u8> {
        let mut link = &mut self.head as *mut *mut Block;
        while !(*link).is_null() {
            let block = *link;
            let start = block as usize;
            let end = start + (*block).size;
            let aligned = Self::align_up(start, align)?;
            let alloc_end = aligned.checked_add(size)?;
            if alloc_end <= end {
                *link = (*block).next;
                // All boundaries are multiples of sizeof(Block), so no tiny
                // remainder is lost and dealloc can recover the exact range.
                if aligned > start {
                    self.add(start, aligned - start);
                }
                if alloc_end < end {
                    self.add(alloc_end, end - alloc_end);
                }
                return Some(aligned as *mut u8);
            }
            link = &mut (*block).next;
        }
        None
    }

    pub unsafe fn alloc(
        &mut self,
        layout: Layout,
        mut grow: impl FnMut(usize, usize) -> Option<usize>,
    ) -> *mut u8 {
        let Some((size, align)) = Self::layout(layout) else {
            return null_mut();
        };
        if let Some(ptr) = self.take(size, align) {
            return ptr;
        }
        let Some(bytes) = Self::align_up(size, 4096) else {
            return null_mut();
        };
        let pages = bytes / 4096;
        let align_pages = (align / 4096).max(1);
        // Amortize small allocations, but retry the exact request under pressure.
        let batch = pages.max(64);
        let range = grow(batch, align_pages)
            .map(|base| (base, batch))
            .or_else(|| {
                if batch != pages {
                    grow(pages, align_pages).map(|base| (base, pages))
                } else {
                    None
                }
            });
        let Some((base, count)) = range else {
            return null_mut();
        };
        self.add(base, count * 4096);
        self.take(size, align).unwrap_or(null_mut())
    }

    pub unsafe fn dealloc(
        &mut self,
        ptr: *mut u8,
        layout: Layout,
        bootstrap_end: usize,
        mut release: impl FnMut(usize, usize),
    ) {
        let Some((size, _)) = Self::layout(layout) else {
            return;
        };
        self.add(ptr as usize, size);
        // Return page-aligned interiors immediately. Keep partial pages in the
        // free list, including their headers; adjacent frees will coalesce them.
        let mut link = &mut self.head as *mut *mut Block;
        while !(*link).is_null() {
            let block = *link;
            let start = block as usize;
            let end = start + (*block).size;
            let first = Self::align_up(start.max(bootstrap_end), 4096).unwrap();
            let last = end & !4095;
            if first < last {
                *link = (*block).next;
                if first > start {
                    self.add(start, first - start);
                    link = &mut (*(start as *mut Block)).next;
                }
                if last < end {
                    self.add(last, end - last);
                }
                release(first, (last - first) / 4096);
            } else {
                link = &mut (*block).next;
            }
        }
    }
}
