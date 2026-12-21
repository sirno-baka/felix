//! In-kernel window manager / compositor.
//!
//! Apps create windows via syscalls, draw into a user buffer, then
//! `wm_flip` copies pixels into the window surface and composes to the LFB.
//! Title bars are drawn only by the WM. No resize in v1. Max 8 windows.

use crate::drivers::framebuffer::{FRAMEBUFFER, Framebuffer};
use crate::drivers::wm_flags::WindowFlags;
use crate::memory::paging::{PAGING, PAGE_SIZE, PTEFlags, phys_to_virt};
use crate::multitasking::task::{MAX_TASKS, TASK_MANAGER};
use crate::sync::mutex::Mutex;
use crate::utils::flags::{FlagOp, Flags};
use crate::{debugln, println};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering};
use embedded_graphics::{
    mono_font::{MonoTextStyle, ascii::FONT_6X10},
    pixelcolor::Rgb888,
    prelude::*,
    text::{Baseline, Text},
};

pub const MAX_WINDOWS: usize = 8;
pub const TITLE_H: u32 = 18;

pub const WM_SHARED_BASE: u32 = 0xA000_0000;
const WM_SHARED_WINDOW_STRIDE: u32 = 0x0100_0000;
const WM_SHARED_BUFFER_STRIDE: u32 = 0x0080_0000;
const WM_SHARED_SURFACE_MAX: usize = WM_SHARED_BUFFER_STRIDE as usize;
/// Close button size (square) inside the title bar.
pub const CLOSE_SZ: i32 = 14;
pub const CLOSE_PAD: i32 = 2;
/// Bottom-right resize grip.
pub const RESIZE_SZ: i32 = 12;

const EV_CAP: usize = 32;

/// Userspace-visible window event (`repr(C)` — must match libfelix).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmEvent {
    /// See `EV_*` constants.
    pub kind: u32,
    pub a: i32,
    pub b: i32,
    pub c: i32,
    pub d: i32,
}

pub const EV_NONE: u32 = 0;
pub const EV_MOUSE_MOVE: u32 = 1;
pub const EV_MOUSE_DOWN: u32 = 2;
pub const EV_MOUSE_UP: u32 = 3;
pub const EV_KEY_DOWN: u32 = 4;
pub const EV_KEY_UP: u32 = 5;
pub const EV_CLOSE: u32 = 6;
pub const EV_FOCUS_IN: u32 = 7;
pub const EV_FOCUS_OUT: u32 = 8;
/// Client size changed: a=client_w, b=client_h.
pub const EV_RESIZE: u32 = 9;
/// Pointer left this window's client area.
pub const EV_MOUSE_LEAVE: u32 = 10;
/// Mouse wheel: a=x, b=y, c=signed wheel steps.
pub const EV_MOUSE_WHEEL: u32 = 11;

/// Fixed ring of window events (drop oldest on overflow).
struct EventQueue {
    buf: [WmEvent; EV_CAP],
    head: usize,
    tail: usize,
}

impl EventQueue {
    const fn new() -> Self {
        Self {
            buf: [WmEvent {
                kind: 0,
                a: 0,
                b: 0,
                c: 0,
                d: 0,
            }; EV_CAP],
            head: 0,
            tail: 0,
        }
    }

    fn push(&mut self, ev: WmEvent) {
        // Pointer IRQs can arrive much faster than a large client can repaint.
        // Intermediate positions have no semantic value when no button edge is
        // between them, so keep only the newest consecutive move. This avoids
        // visible hover lag without dropping clicks or key events.
        if ev.kind == EV_MOUSE_MOVE && self.head != self.tail {
            let last = (self.tail + EV_CAP - 1) % EV_CAP;
            if self.buf[last].kind == EV_MOUSE_MOVE {
                self.buf[last] = ev;
                return;
            }
        }
        let next = (self.tail + 1) % EV_CAP;
        if next == self.head {
            // full — drop oldest
            self.head = (self.head + 1) % EV_CAP;
        }
        self.buf[self.tail] = ev;
        self.tail = next;
    }

    fn pop(&mut self) -> Option<WmEvent> {
        if self.head == self.tail {
            return None;
        }
        let ev = self.buf[self.head];
        self.head = (self.head + 1) % EV_CAP;
        Some(ev)
    }

    fn is_empty(&self) -> bool {
        self.head == self.tail
    }
}

/// Set after successful `init()` — kernel print goes to E9 only.
pub static WM_READY: AtomicBool = AtomicBool::new(false);

pub fn is_ready() -> bool {
    WM_READY.load(Ordering::Relaxed)
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct WmFlipRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub pitch: u32,
    pub pixels: *const u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmSharedInfo {
    pub buffers: [u32; 2],
    pub len: u32,
    pub pitch: u32,
    pub width: u32,
    pub height: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmDirtyRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct WindowInfo {
    pub id: u32,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub client_w: u32,
    pub client_h: u32,
    pub pitch: u32,
    pub focused: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowListItem {
    pub id: u8,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub focused: u8,
    pub visible: u8,
    pub owner_slot: i8,
    pub title: [u8; 32],
}

struct Surface {
    width: u32,
    height: u32,
    pitch: u32,
    pixels: Vec<u8>,
}

struct SharedBuffer {
    user_addr: u32,
    len: usize,
    width: u32,
    height: u32,
    pitch: u32,
    frames: Vec<u32>,
}

impl SharedBuffer {
    fn copy_span_to(&self, mut offset: usize, mut dst: *mut u8, mut len: usize) {
        while len > 0 && offset < self.len {
            let page = offset / PAGE_SIZE;
            let in_page = offset % PAGE_SIZE;
            let chunk = len.min(PAGE_SIZE - in_page).min(self.len - offset);
            let Some(&frame) = self.frames.get(page) else {
                break;
            };
            let src = (phys_to_virt(frame << 12) as *const u8).wrapping_add(in_page);
            unsafe {
                core::ptr::copy_nonoverlapping(src, dst, chunk);
                dst = dst.add(chunk);
            }
            offset += chunk;
            len -= chunk;
        }
    }
}

struct SharedSurfaces {
    buffers: [SharedBuffer; 2],
    front: usize,
}

impl Surface {
    fn new(width: u32, height: u32) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let pitch = width.saturating_mul(4);
        let size = (pitch as usize).checked_mul(height as usize)?;
        // Cap single surface (~8 MiB) — kernel heap is only 16 MiB total.
        if size > 8 * 1024 * 1024 {
            crate::debugln!(
                "[wm] surface too large {}x{} = {} bytes (>8MiB)",
                width,
                height,
                size
            );
            return None;
        }
        Some(Self {
            width,
            height,
            pitch,
            pixels: Vec::new(),
        })
    }

    fn ensure_pixels(&mut self) -> bool {
        if !self.pixels.is_empty() {
            return true;
        }
        let size = (self.pitch as usize).saturating_mul(self.height as usize);
        if self.pixels.try_reserve_exact(size).is_err() {
            return false;
        }
        self.pixels.resize(size, 0);
        for chunk in self.pixels.chunks_exact_mut(4) {
            chunk[0] = 0x20;
            chunk[1] = 0x18;
            chunk[2] = 0x10;
            chunk[3] = 0;
        }
        true
    }

    fn clear(&mut self, color: u32) {
        if !self.ensure_pixels() {
            return;
        }
        let b = (color & 0xFF) as u8;
        let g = ((color >> 8) & 0xFF) as u8;
        let r = ((color >> 16) & 0xFF) as u8;
        for chunk in self.pixels.chunks_exact_mut(4) {
            chunk[0] = b;
            chunk[1] = g;
            chunk[2] = r;
            chunk[3] = 0;
        }
    }

    /// Caller MUST hold interrupts disabled so timer cannot switch CR3
    /// while we touch the user pointer.
    fn copy_rect_from_user(
        &mut self,
        src: *const u8,
        src_pitch: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) {
        if src.is_null() || src_pitch < 4 || !self.ensure_pixels() {
            return;
        }
        let w = w.min(self.width.saturating_sub(x));
        let h = h.min(self.height.saturating_sub(y));
        let row = (w as usize).saturating_mul(4);
        for yy in 0..h as usize {
            let from = unsafe {
                src.add((y as usize + yy).saturating_mul(src_pitch as usize) + x as usize * 4)
            };
            let to = (y as usize + yy).saturating_mul(self.pitch as usize) + x as usize * 4;
            if to + row > self.pixels.len() {
                break;
            }
            unsafe {
                core::ptr::copy_nonoverlapping(from, self.pixels.as_mut_ptr().add(to), row);
            }
        }
    }

    fn copy_from_user(&mut self, src: *const u8, len: usize) {
        if src.is_null() || len == 0 || !self.ensure_pixels() {
            return;
        }
        let n = len.min(self.pixels.len());
        unsafe {
            core::ptr::copy_nonoverlapping(src, self.pixels.as_mut_ptr(), n);
        }
    }
}

fn shared_user_addr(slot_index: u8, buffer_index: usize) -> u32 {
    WM_SHARED_BASE
        + slot_index as u32 * WM_SHARED_WINDOW_STRIDE
        + buffer_index as u32 * WM_SHARED_BUFFER_STRIDE
}

fn allocate_shared_buffer(
    slot_index: u8,
    buffer_index: usize,
    width: u32,
    height: u32,
) -> Option<SharedBuffer> {
    let pitch = width.checked_mul(4)?;
    let len = (pitch as usize).checked_mul(height as usize)?;
    if len == 0 || len > WM_SHARED_SURFACE_MAX {
        return None;
    }
    let pages = (len + PAGE_SIZE - 1) / PAGE_SIZE;
    let mut frames = Vec::new();
    if frames.try_reserve_exact(pages).is_err() {
        return None;
    }
    {
        let mut paging = unsafe { PAGING.lock() };
        for _ in 0..pages {
            frames.push(paging.alloc_phys_frame());
        }
    }
    for &frame in &frames {
        unsafe {
            core::ptr::write_bytes(phys_to_virt(frame << 12) as *mut u8, 0, PAGE_SIZE);
        }
    }
    Some(SharedBuffer {
        user_addr: shared_user_addr(slot_index, buffer_index),
        len,
        width,
        height,
        pitch,
        frames,
    })
}

fn map_shared_surfaces_into_task(current_slot: usize, shared: &SharedSurfaces) -> bool {
    if current_slot == 0 || current_slot >= MAX_TASKS as usize {
        return false;
    }
    unsafe {
        let Some(task) = TASK_MANAGER.tasks[current_slot].as_mut() else {
            return false;
        };

        for buffer in &shared.buffers {
            for page in 0..buffer.frames.len() {
                let va = buffer.user_addr + (page * PAGE_SIZE) as u32;
                if task.pd().translate(va).is_some() {
                    return false;
                }
            }
        }

        for buffer in &shared.buffers {
            for (page, &frame) in buffer.frames.iter().enumerate() {
                let va = buffer.user_addr + (page * PAGE_SIZE) as u32;
                let _ = task.page_refcounts.inc(va);
                let mut alloc_pt = || PAGING.lock().alloc_frame();
                task.pd_mut().map(
                    va >> 12,
                    frame,
                    PTEFlags::new().present().writable().user().dirty(),
                    &mut alloc_pt,
                );
            }
        }
    }
    true
}

fn free_shared_buffer(buffer: SharedBuffer) {
    let mut paging = unsafe { PAGING.lock() };
    for frame in buffer.frames {
        paging.free_phys_frame(frame);
    }
}

fn shared_info(shared: &SharedSurfaces) -> WmSharedInfo {
    WmSharedInfo {
        buffers: [shared.buffers[0].user_addr, shared.buffers[1].user_addr],
        len: shared.buffers[0].len as u32,
        pitch: shared.buffers[0].pitch,
        width: shared.buffers[0].width,
        height: shared.buffers[0].height,
    }
}

fn release_shared_surfaces(owner_slot: i8, shared: SharedSurfaces) {
    if owner_slot >= 0 && (owner_slot as usize) < MAX_TASKS as usize {
        unsafe {
            if let Some(task) = TASK_MANAGER.tasks[owner_slot as usize].as_mut() {
                let pd_phys = task.page_dir_phys;
                for buffer in &shared.buffers {
                    for (page, &frame) in buffer.frames.iter().enumerate() {
                        let va = buffer.user_addr + (page * PAGE_SIZE) as u32;
                        if task.pd().translate(va).map(|phys| phys >> 12) == Some(frame) {
                            task.pd_mut().unmap(va);
                            let _ = crate::smp::shootdown_tlb(pd_phys, va);
                            let _ = task.page_refcounts.dec(va);
                        }
                    }
                }
            }
        }
    }

    let mut paging = unsafe { PAGING.lock() };
    for buffer in shared.buffers {
        for frame in buffer.frames {
            paging.free_phys_frame(frame);
        }
    }
}

/// Disable IF for the duration of `f`. Restores previous IF state.
#[inline]
fn without_interrupts<R>(f: impl FnOnce() -> R) -> R {
    let eflags: u32;
    unsafe {
        core::arch::asm!("pushfd; pop {}", out(reg) eflags);
        core::arch::asm!("cli");
    }
    let r = f();
    if (eflags & (1 << 9)) != 0 {
        unsafe {
            core::arch::asm!("sti");
        }
    }
    r
}

struct Window {
    id: u8,
    slot_index: u8,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    z: u8,
    focused: bool,
    visible: bool,
    title: [u8; 32],
    flags: WindowFlags,
    surface: Surface,
    shared: Option<SharedSurfaces>,
    owner_slot: i8, // task slot that created it (-1 = kernel)
    events: EventQueue,
}

impl Window {
    // Добавь эти методы в начало impl Window
    fn has_title_bar(&self) -> bool {
        !self.flags.is_enable(WindowFlags::FRAMELESS_WINDOW_HINT)
            && self.flags.is_enable(WindowFlags::WINDOW_TITLE_HINT)
    }

    fn title_height(&self) -> u32 {
        if self.has_title_bar() { TITLE_H } else { 0 }
    }

    fn client_rect(&self) -> (i32, i32, u32, u32) {
        let th = self.title_height() as i32;
        (
            self.x,
            self.y + th,
            self.w,
            self.h.saturating_sub(th as u32),
        )
    }

    fn title_str(&self) -> &str {
        let end = self
            .title
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(self.title.len());
        core::str::from_utf8(&self.title[..end]).unwrap_or("")
    }

    fn rect(&self) -> DirtyRect {
        DirtyRect::new(self.x, self.y, self.w, self.h)
    }

    fn info(&self) -> WindowInfo {
        WindowInfo {
            id: self.id as u32,
            x: self.x,
            y: self.y,
            w: self.w,
            h: self.h,
            client_w: self.surface.width,
            client_h: self.surface.height,
            pitch: self.surface.pitch,
            focused: if self.focused { 1 } else { 0 },
        }
    }
}

/// Active title-bar drag: window id + cursor offset from window origin.
#[derive(Clone, Copy)]
struct DragState {
    id: u8,
    grab_dx: i32,
    grab_dy: i32,
    /// 0 = title move, 1 = bottom-right resize
    kind: u8,
    orig_w: u32,
    orig_h: u32,
}

const MIN_VISIBLE_TITLE_W: i32 = 64;

#[inline]
fn clamp_window_position(
    screen_w: u32,
    screen_h: u32,
    window_w: u32,
    _window_h: u32,
    x: i32,
    y: i32,
) -> (i32, i32) {
    // Windows may be parked partially off the left/right/bottom edges, but
    // enough of the title bar must remain visible to grab the window and pull
    // it back. Keep the whole title bar vertically accessible.
    let visible_w = MIN_VISIBLE_TITLE_W.min(window_w as i32).max(1);
    let min_x = visible_w.saturating_sub(window_w as i32);
    let max_x = (screen_w as i32).saturating_sub(visible_w);
    let max_y = (screen_h as i32).saturating_sub(TITLE_H as i32).max(0);
    (x.clamp(min_x, max_x), y.clamp(0, max_y))
}

#[derive(Clone, Copy, Debug)]
struct DirtyRect {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

impl DirtyRect {
    const fn new(x: i32, y: i32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    fn is_empty(self) -> bool {
        self.w == 0 || self.h == 0
    }

    fn right(self) -> i32 {
        self.x.saturating_add(self.w as i32)
    }

    fn bottom(self) -> i32 {
        self.y.saturating_add(self.h as i32)
    }

    fn intersects(self, other: Self) -> bool {
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }

    fn intersection(self, other: Self) -> Option<Self> {
        if !self.intersects(other) {
            return None;
        }
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        Some(Self::new(
            x,
            y,
            right.saturating_sub(x) as u32,
            bottom.saturating_sub(y) as u32,
        ))
    }

    fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        Self::new(
            x,
            y,
            right.saturating_sub(x) as u32,
            bottom.saturating_sub(y) as u32,
        )
    }
}

pub struct Compositor {
    screen_w: u32,
    screen_h: u32,
    bg: u32,
    windows: [Option<Window>; MAX_WINDOWS],
    next_id: u8,
    next_z: u8,
    drag: Option<DragState>,
    hovered_client: Option<u8>,
    mouse_capture: Option<u8>,
    /// Position of the cursor layer currently represented by the framebuffer.
    /// Mouse IRQ state may already be newer; pending input advances these only
    /// while the compositor owns WM.
    cursor_x: i32,
    cursor_y: i32,
    dirty: Option<DirtyRect>,
}

impl Compositor {
    pub const fn empty() -> Self {
        Self {
            screen_w: 0,
            screen_h: 0,
            bg: 0x0020_2830,
            windows: [None, None, None, None, None, None, None, None],
            next_id: 1,
            next_z: 1,
            drag: None,
            hovered_client: None,
            mouse_capture: None,
            cursor_x: 0,
            cursor_y: 0,
            dirty: None,
        }
    }

    pub fn get_window_list(&self) -> Vec<WindowListItem> {
        self.windows
            .iter()
            .filter_map(|opt| opt.as_ref())
            .map(|w| WindowListItem {
                id: w.id,
                x: w.x,
                y: w.y,
                w: w.w,
                h: w.h,
                focused: u8::from(w.focused),
                visible: u8::from(w.visible),
                owner_slot: w.owner_slot,
                title: w.title,
            })
            .collect()
    }

    fn slot_free(&self) -> Option<usize> {
        self.windows.iter().position(|w| w.is_none())
    }

    fn find_mut(&mut self, id: u8) -> Option<&mut Window> {
        self.windows
            .iter_mut()
            .filter_map(|s| s.as_mut())
            .find(|w| w.id == id)
    }

    fn find(&self, id: u8) -> Option<&Window> {
        self.windows
            .iter()
            .filter_map(|s| s.as_ref())
            .find(|w| w.id == id)
    }

    fn sorted_ids(&self) -> [Option<u8>; MAX_WINDOWS] {
        let mut ids: [Option<u8>; MAX_WINDOWS] = [None; MAX_WINDOWS];
        let mut zs: [u8; MAX_WINDOWS] = [0; MAX_WINDOWS];
        let mut layers: [u8; MAX_WINDOWS] = [0; MAX_WINDOWS];
        let mut n = 0;
        for w in self.windows.iter().flatten() {
            if !w.visible {
                continue;
            }
            ids[n] = Some(w.id);
            zs[n] = w.z;
            layers[n] = if w.flags.is_enable(WindowFlags::ALWAYS_ON_TOP_HINT) { 1 } else { 0 };
            n += 1;
        }
        // insertion sort by compositor layer first, then z ascending.
        for i in 1..n {
            let mut j = i;
            while j > 0
                && (layers[j - 1] > layers[j]
                    || (layers[j - 1] == layers[j] && zs[j - 1] > zs[j]))
            {
                layers.swap(j - 1, j);
                zs.swap(j - 1, j);
                ids.swap(j - 1, j);
                j -= 1;
            }
        }
        ids
    }

    /// Top-most client under a screen coordinate. A title bar/border blocks
    /// windows below it but is not itself a client event target.
    fn client_at(&self, x: i32, y: i32) -> Option<(u8, i32, i32)> {
        let ids = self.sorted_ids();
        for id in ids.iter().rev().flatten() {
            let Some(w) = self.find(*id) else {
                continue;
            };
            let th = w.title_height() as i32;
            let cx = x - w.x;
            let cy = y - (w.y + th);
            let client_h = w.h.saturating_sub(th as u32) as i32;
            if cx >= 0 && cy >= 0 && cx < w.w as i32 && cy < client_h {
                return Some((*id, cx, cy));
            }
            if x >= w.x && x < w.x + w.w as i32 && y >= w.y && y < w.y + w.h as i32 {
                return None;
            }
        }
        None
    }

    #[inline]
    fn cursor_rect_at(x: i32, y: i32) -> DirtyRect {
        DirtyRect::new(
            x,
            y,
            crate::drivers::mouse::CUR_W as u32,
            crate::drivers::mouse::CUR_H as u32,
        )
    }

    #[inline]
    fn cursor_rect(&self) -> DirtyRect {
        Self::cursor_rect_at(self.cursor_x, self.cursor_y)
    }

    #[inline]
    fn draw_cursor_overlay(&self, fb: &mut Framebuffer, clip: DirtyRect) {
        if !self.cursor_rect().intersects(clip) {
            return;
        }
        crate::drivers::mouse::draw_cursor_clipped(
            fb,
            self.cursor_x,
            self.cursor_y,
            clip.x,
            clip.y,
            clip.w,
            clip.h,
        );
    }

    /// Advance the compositor cursor and reconstruct just the pixels touched by
    /// the old/new cursor rectangles. If the framebuffer is momentarily owned
    /// elsewhere, retain the damage for the next compositor pass.
    fn redraw_cursor_transition(&mut self, old: DirtyRect) {
        let _profile = crate::observability::profile(6);
        let dirty = old.union(self.cursor_rect());
        if let Some(mut guard) = FRAMEBUFFER.try_lock() {
            if let Some(fb) = guard.as_mut() {
                self.compose_region(fb, dirty);
                return;
            }
        }
        self.mark_dirty(dirty);
    }

    fn mark_dirty(&mut self, rect: DirtyRect) {
        self.dirty = Some(match self.dirty {
            Some(old) => old.union(rect),
            None => rect,
        });
    }

    fn mark_window_dirty(&mut self, id: u8) {
        if let Some(w) = self.find(id) {
            self.mark_dirty(w.rect());
        }
    }

    /// Full redraw. Kept for initial framebuffer setup / explicit full invalidate.
    pub fn compose(&self) {
        let mut guard = FRAMEBUFFER.lock();
        let Some(fb) = guard.as_mut() else {
            return;
        };
        fb.fill_fast(self.bg);

        for id in self.sorted_ids().iter().flatten() {
            if let Some(w) = self.find(*id) {
                self.draw_window_clipped(fb, w, DirtyRect::new(0, 0, self.screen_w, self.screen_h));
            }
        }
        self.draw_cursor_overlay(
            fb,
            DirtyRect::new(0, 0, self.screen_w, self.screen_h),
        );
    }

    /// Compose one dirty region. The region is first restored from the desktop
    /// background, then every visible window intersecting it is replayed in Z order.
    fn compose_region(&self, fb: &mut Framebuffer, dirty: DirtyRect) {
        if dirty.is_empty() {
            return;
        }

        fill_rect_clipped(fb, dirty, 0, 0, self.screen_w, self.screen_h, self.bg);

        for id in self.sorted_ids().iter().flatten() {
            if let Some(w) = self.find(*id) {
                if w.rect().intersects(dirty) {
                    self.draw_window_clipped(fb, w, dirty);
                }
            }
        }

        self.draw_cursor_overlay(fb, dirty);
    }

    /// Redraw an opaque client region without ever touching pixels covered
    /// by higher-Z windows. The previous implementation painted the lower
    /// window first and replayed upper windows afterwards; that intermediate
    /// state was visible as a flash when a terminal behind video redrew.
    fn compose_opaque_region(&self, fb: &mut Framebuffer, id: u8, region: DirtyRect) {
        const MAX_PIECES: usize = 64;

        let Some(target) = self.find(id) else {
            return;
        };
        if !target.visible {
            return;
        }
        let Some(initial) = target.rect().intersection(region) else {
            return;
        };

        let target_z = target.z;
        let mut current = [DirtyRect::new(0, 0, 0, 0); MAX_PIECES];
        let mut next = [DirtyRect::new(0, 0, 0, 0); MAX_PIECES];
        let mut current_len = 1usize;
        current[0] = initial;

        for oid in self.sorted_ids().iter().flatten() {
            if *oid == id {
                continue;
            }
            let Some(upper) = self.find(*oid) else {
                continue;
            };
            if !upper.visible || upper.z <= target_z {
                continue;
            }

            let cut = upper.rect();
            let mut next_len = 0usize;
            let mut overflow = false;

            for src in current[..current_len].iter().copied() {
                let Some(hit) = src.intersection(cut) else {
                    if next_len < MAX_PIECES {
                        next[next_len] = src;
                        next_len += 1;
                    } else {
                        overflow = true;
                    }
                    continue;
                };

                let candidates = [
                    DirtyRect::new(
                        src.x,
                        src.y,
                        src.w,
                        hit.y.saturating_sub(src.y) as u32,
                    ),
                    DirtyRect::new(
                        src.x,
                        hit.bottom(),
                        src.w,
                        src.bottom().saturating_sub(hit.bottom()) as u32,
                    ),
                    DirtyRect::new(
                        src.x,
                        hit.y,
                        hit.x.saturating_sub(src.x) as u32,
                        hit.h,
                    ),
                    DirtyRect::new(
                        hit.right(),
                        hit.y,
                        src.right().saturating_sub(hit.right()) as u32,
                        hit.h,
                    ),
                ];

                for piece in candidates {
                    if piece.is_empty() {
                        continue;
                    }
                    if next_len < MAX_PIECES {
                        next[next_len] = piece;
                        next_len += 1;
                    } else {
                        overflow = true;
                        break;
                    }
                }
            }

            if overflow {
                // With MAX_WINDOWS=8 this should not occur in normal layouts.
                // Preserve correctness rather than drawing through an occluder.
                return;
            }

            core::mem::swap(&mut current, &mut next);
            current_len = next_len;
            if current_len == 0 {
                return;
            }
        }

        for clip in current[..current_len].iter().copied() {
            self.draw_window_clipped(fb, target, clip);
        }

        self.draw_cursor_overlay(fb, region);
    }

    /// Smooth interactive window movement.
    ///
    /// Paint the new window position first, then restore only the part of
    /// the old position that became exposed. This deliberately avoids the
    /// clear-first path used by compose_region(), which causes visible
    /// background flashes during mouse dragging.
    fn compose_move(&self, id: u8, old: DirtyRect, new: DirtyRect) {
        if old.is_empty() && new.is_empty() {
            return;
        }

        let mut guard = FRAMEBUFFER.lock();
        let Some(fb) = guard.as_mut() else {
            return;
        };

        // 1. Paint new position first.
        self.compose_opaque_region(fb, id, new);

        // 2. Restore old exposed pixels only.
        if let Some(overlap) = old.intersection(new) {
            let old_right = old.right();
            let old_bottom = old.bottom();
            let overlap_right = overlap.right();
            let overlap_bottom = overlap.bottom();

            // old - new = at most four rectangles.
            let strips = [
                // top
                DirtyRect::new(old.x, old.y, old.w, overlap.y.saturating_sub(old.y) as u32),
                // bottom
                DirtyRect::new(
                    old.x,
                    overlap_bottom,
                    old.w,
                    old_bottom.saturating_sub(overlap_bottom) as u32,
                ),
                // left
                DirtyRect::new(
                    old.x,
                    overlap.y,
                    overlap.x.saturating_sub(old.x) as u32,
                    overlap.h,
                ),
                // right
                DirtyRect::new(
                    overlap_right,
                    overlap.y,
                    old_right.saturating_sub(overlap_right) as u32,
                    overlap.h,
                ),
            ];

            for rect in strips {
                if !rect.is_empty() {
                    self.compose_region(fb, rect);
                }
            }
        } else {
            // Completely different position: restore the entire old area.
            self.compose_region(fb, old);
        }

    }

    /// Region-aware client update. The client surface is opaque, so paint the
    /// updated pixels directly and replay only higher-Z windows. Do not clear
    /// the region to the desktop first: that clear was visible as a flash on
    /// every terminal keystroke.
    pub fn compose_client_rect(&self, id: u8, rx: u32, ry: u32, rw: u32, rh: u32) {
        let Some(w) = self.find(id) else {
            return;
        };
        if !w.visible || rw == 0 || rh == 0 {
            return;
        }

        let rect = DirtyRect::new(
            w.x.saturating_add(rx as i32),
            w.y.saturating_add(w.title_height() as i32)
                .saturating_add(ry as i32),
            rw,
            rh,
        );

        let mut guard = FRAMEBUFFER.lock();
        let Some(fb) = guard.as_mut() else {
            return;
        };
        self.compose_opaque_region(fb, id, rect);
    }

    /// Compatibility wrapper: compose exactly this window's current rectangle.
    pub fn compose_window(&self, id: u8) {
        let Some(w) = self.find(id) else {
            return;
        };
        if !w.visible {
            return;
        }

        let mut guard = FRAMEBUFFER.lock();
        let Some(fb) = guard.as_mut() else {
            return;
        };
        self.compose_region(fb, w.rect());
    }

    /// Consume the compositor dirty region.
    ///
    /// No full-screen clear and no whole-window replay: only the merged dirty
    /// rectangle is restored and only intersecting windows are redrawn.
    pub fn compose_dirty(&mut self) {
        let _profile = crate::observability::profile(5);
        publish_input_focus(self);
        let Some(dirty) = self.dirty.take() else {
            return;
        };

        let mut guard = FRAMEBUFFER.lock();
        let Some(fb) = guard.as_mut() else {
            self.dirty = Some(dirty);
            return;
        };

        self.compose_region(fb, dirty);
    }

    fn draw_window_clipped(&self, fb: &mut Framebuffer, w: &Window, clip: DirtyRect) {
        let window_rect = w.rect();
        let Some(_) = window_rect.intersection(clip) else {
            return;
        };

        let is_frameless = w.flags.is_enable(WindowFlags::FRAMELESS_WINDOW_HINT);
        let th = w.title_height();

        if th > 0 {
            let title_color = if w.focused { 0x003A_7CA5 } else { 0x0040_4850 };
            fill_rect_clipped(fb, clip, w.x, w.y, w.w, th, title_color);

            fill_rect_clipped(fb, clip, w.x, w.y + th as i32 - 1, w.w, 1, 0x0010_1010);

            draw_title_text_clipped(fb, clip, w.x + 6, w.y + 4, w.title_str());

            if w.flags.is_enable(WindowFlags::WINDOW_CLOSE_BUTTON_HINT) {
                draw_close_button_clipped(fb, clip, w);
            }
        }

        let (cx, cy, cw, ch) = w.client_rect();
        if ch > 0 {
            if let Some(client_clip) = DirtyRect::new(cx, cy, cw, ch).intersection(clip) {
                let sx = client_clip.x.saturating_sub(cx) as u32;
                let sy = client_clip.y.saturating_sub(cy) as u32;
                if let Some(shared) = w.shared.as_ref() {
                    blit_shared_rect(
                        fb,
                        client_clip.x.max(0) as u32,
                        client_clip.y.max(0) as u32,
                        sx,
                        sy,
                        client_clip.w,
                        client_clip.h,
                        &shared.buffers[shared.front],
                    );
                } else if !w.surface.pixels.is_empty() {
                    blit_surface_rect(
                        fb,
                        client_clip.x.max(0) as u32,
                        client_clip.y.max(0) as u32,
                        sx,
                        sy,
                        client_clip.w,
                        client_clip.h,
                        &w.surface,
                    );
                } else {
                    fill_rect_clipped(
                        fb,
                        clip,
                        client_clip.x,
                        client_clip.y,
                        client_clip.w,
                        client_clip.h,
                        0x0010_1820,
                    );
                }
            }
        }

        if !is_frameless {
            let wr = window_rect;
            fill_rect_clipped(fb, clip, wr.x, wr.y, wr.w, 1, 0x0000_0000);
            if wr.h > 0 {
                fill_rect_clipped(fb, clip, wr.x, wr.y + wr.h as i32 - 1, wr.w, 1, 0x0000_0000);
            }
            fill_rect_clipped(fb, clip, wr.x, wr.y, 1, wr.h, 0x0000_0000);
            if wr.w > 0 {
                fill_rect_clipped(fb, clip, wr.x + wr.w as i32 - 1, wr.y, 1, wr.h, 0x0000_0000);
            }
        }
    }

    fn draw_window(&self, fb: &mut Framebuffer, w: &Window) {
        self.draw_window_clipped(fb, w, DirtyRect::new(0, 0, self.screen_w, self.screen_h));
    }
}

fn fill_rect_clipped(
    fb: &mut Framebuffer,
    clip: DirtyRect,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    color: u32,
) {
    let Some(r) = DirtyRect::new(x, y, w, h).intersection(clip) else {
        return;
    };
    if r.x < 0 || r.y < 0 {
        // The compositor's dirty region is normally screen-clipped, but keep
        // this helper safe for windows partially outside the screen.
        let screen = DirtyRect::new(0, 0, fb.info.width as u32, fb.info.height as u32);
        let Some(r) = r.intersection(screen) else {
            return;
        };
        fb.fill_rect(r.x as u32, r.y as u32, r.w, r.h, color);
        return;
    }
    fb.fill_rect(r.x as u32, r.y as u32, r.w, r.h, color);
}

struct ClippedFramebuffer<'a> {
    fb: &'a mut Framebuffer,
    clip: DirtyRect,
}

impl OriginDimensions for ClippedFramebuffer<'_> {
    fn size(&self) -> Size {
        Size::new(self.fb.info.width as u32, self.fb.info.height as u32)
    }
}

impl DrawTarget for ClippedFramebuffer<'_> {
    type Color = Rgb888;
    type Error = core::convert::Infallible;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Pixel<Self::Color>>,
    {
        for Pixel(point, color) in pixels {
            let x = point.x;
            let y = point.y;
            if x < self.clip.x
                || x >= self.clip.right()
                || y < self.clip.y
                || y >= self.clip.bottom()
                || x < 0
                || y < 0
                || x >= self.fb.info.width as i32
                || y >= self.fb.info.height as i32
            {
                continue;
            }

            let packed = ((color.r() as u32) << 16) | ((color.g() as u32) << 8) | color.b() as u32;
            self.fb.put_pixel_raw(x as u32, y as u32, packed);
        }
        Ok(())
    }
}

fn draw_title_text_clipped(fb: &mut Framebuffer, clip: DirtyRect, x: i32, y: i32, text: &str) {
    let style = MonoTextStyle::new(&FONT_6X10, Rgb888::new(0xF0, 0xF0, 0xF0));
    let pos = Point::new(x, y);
    let mut target = ClippedFramebuffer { fb, clip };
    without_interrupts(|| {
        let _ = Text::with_baseline(text, pos, style, Baseline::Top).draw(&mut target);
    });
}

fn draw_close_button_clipped(fb: &mut Framebuffer, clip: DirtyRect, w: &Window) {
    let (x1, y1, x2, y2) = close_rect(w);
    if x2 <= x1 || y2 <= y1 {
        return;
    }

    fill_rect_clipped(
        fb,
        clip,
        x1,
        y1,
        (x2 - x1) as u32,
        (y2 - y1) as u32,
        0x00C0_4040,
    );

    let x0 = x1 + 3;
    let y0 = y1 + 3;
    let x1b = x2 - 4;
    let y1b = y2 - 4;

    let mut px = x0;
    let mut py = y0;
    while px <= x1b && py <= y1b {
        put_pixel_clipped(fb, clip, px, py, 0x00F0_F0_F0);
        if px + 1 <= x1b {
            put_pixel_clipped(fb, clip, px + 1, py, 0x00F0_F0_F0);
        }
        px += 1;
        py += 1;
    }

    px = x1b;
    py = y0;
    while px >= x0 && py <= y1b {
        put_pixel_clipped(fb, clip, px, py, 0x00F0_F0_F0);
        if px > x0 {
            put_pixel_clipped(fb, clip, px - 1, py, 0x00F0_F0_F0);
        }
        if px == i32::MIN {
            break;
        }
        px -= 1;
        py += 1;
    }
}

#[inline]
fn put_pixel_clipped(fb: &mut Framebuffer, clip: DirtyRect, x: i32, y: i32, color: u32) {
    if x >= clip.x
        && x < clip.right()
        && y >= clip.y
        && y < clip.bottom()
        && x >= 0
        && y >= 0
        && x < fb.info.width as i32
        && y < fb.info.height as i32
    {
        fb.put_pixel_raw(x as u32, y as u32, color);
    }
}

fn blit_surface_rect(
    fb: &mut Framebuffer,
    dx: u32,
    dy: u32,
    sx: u32,
    sy: u32,
    w: u32,
    h: u32,
    surf: &Surface,
) {
    if sx >= surf.width
        || sy >= surf.height
        || dx >= fb.info.width as u32
        || dy >= fb.info.height as u32
    {
        return;
    }
    let w = w.min(surf.width - sx).min(fb.info.width as u32 - dx);
    let h = h.min(surf.height - sy).min(fb.info.height as u32 - dy);
    if fb.info.bpp != 32 {
        let bytespp = (fb.info.bpp as usize + 7) / 8;
        for y in 0..h as usize {
            let src = (sy as usize + y) * surf.pitch as usize + sx as usize * 4;
            let dst = (dy as usize + y) * fb.info.pitch as usize + dx as usize * bytespp;
            unsafe {
                super::pixel::copy_bgrx_row(
                    &surf.pixels[src..src + w as usize * 4],
                    core::slice::from_raw_parts_mut(
                        (fb.virt_base as *mut u8).add(dst), w as usize * bytespp,
                    ), fb.info.bpp,
                );
            }
        }
        return;
    }
    let dst_pitch = fb.info.pitch as usize;
    let src_pitch = surf.pitch as usize;
    let row = w as usize * 4;
    for y in 0..h as usize {
        let src = (sy as usize + y) * src_pitch + sx as usize * 4;
        let dst = (dy as usize + y) * dst_pitch + dx as usize * 4;
        unsafe {
            core::ptr::copy_nonoverlapping(
                surf.pixels.as_ptr().add(src),
                (fb.virt_base as *mut u8).add(dst),
                row,
            );
        }
    }
}

fn blit_shared_rect(
    fb: &mut Framebuffer,
    dx: u32,
    dy: u32,
    sx: u32,
    sy: u32,
    w: u32,
    h: u32,
    surf: &SharedBuffer,
) {
    if sx >= surf.width
        || sy >= surf.height
        || dx >= fb.info.width as u32
        || dy >= fb.info.height as u32
    {
        return;
    }
    let w = w.min(surf.width - sx).min(fb.info.width as u32 - dx);
    let h = h.min(surf.height - sy).min(fb.info.height as u32 - dy);
    if fb.info.bpp != 32 {
        // Shared surfaces can consist of noncontiguous physical pages. Read
        // bounded BGRX spans through copy_span_to before packing for scanout.
        let mut pixels = [0u8; 256];
        let bytespp = (fb.info.bpp as usize + 7) / 8;
        for y in 0..h as usize {
            let mut x = 0usize;
            while x < w as usize {
                let count = (w as usize - x).min(pixels.len() / 4);
                let src = (sy as usize + y) * surf.pitch as usize + (sx as usize + x) * 4;
                surf.copy_span_to(src, pixels.as_mut_ptr(), count * 4);
                let dst = (dy as usize + y) * fb.info.pitch as usize
                    + (dx as usize + x) * bytespp;
                unsafe {
                    super::pixel::copy_bgrx_row(
                        &pixels[..count * 4],
                        core::slice::from_raw_parts_mut(
                            (fb.virt_base as *mut u8).add(dst), count * bytespp,
                        ), fb.info.bpp,
                    );
                }
                x += count;
            }
        }
        return;
    }
    let dst_pitch = fb.info.pitch as usize;
    let src_pitch = surf.pitch as usize;
    let row = w as usize * 4;
    for y in 0..h as usize {
        let src = (sy as usize + y) * src_pitch + sx as usize * 4;
        let dst = (dy as usize + y) * dst_pitch + dx as usize * 4;
        let dst_ptr = unsafe { (fb.virt_base as *mut u8).add(dst) };
        surf.copy_span_to(src, dst_ptr, row);
    }
}

fn blit_surface(fb: &mut Framebuffer, dx: u32, dy: u32, w: u32, h: u32, surf: &Surface) {
    let fb_w = fb.info.width as u32;
    let fb_h = fb.info.height as u32;
    if dx >= fb_w || dy >= fb_h || w == 0 || h == 0 {
        return;
    }
    let w = w.min(fb_w - dx).min(surf.width);
    let h = h.min(fb_h - dy).min(surf.height);

    // Fast path: 32bpp — memcpy rows under cli so timer cannot switch CR3
    // away from the PD that has the LFB mapped.
    if fb.info.bpp == 32 {
        let fb_pitch = fb.info.pitch as usize;
        let src_pitch = surf.pitch as usize;
        let row_bytes = (w as usize) * 4;
        let fb_base = fb.virt_base as *mut u8;
        without_interrupts(|| unsafe {
            for row in 0..h as usize {
                let src = surf.pixels.as_ptr().add(row * src_pitch);
                let dst = fb_base.add((dy as usize + row) * fb_pitch + (dx as usize) * 4);
                core::ptr::copy_nonoverlapping(src, dst, row_bytes);
            }
        });
        return;
    }

    without_interrupts(|| {
        for row in 0..h {
            let src_off = (row as usize) * (surf.pitch as usize);
            let dst_y = dy + row;
            for col in 0..w {
                let s = src_off + (col as usize) * 4;
                if s + 3 >= surf.pixels.len() {
                    break;
                }
                let b = surf.pixels[s] as u32;
                let g = surf.pixels[s + 1] as u32;
                let r = surf.pixels[s + 2] as u32;
                let color = (r << 16) | (g << 8) | b;
                fb.put_pixel_raw(dx + col, dst_y, color);
            }
        }
    });
}

fn draw_title_text(fb: &mut Framebuffer, x: u32, y: u32, text: &str) {
    let style = MonoTextStyle::new(&FONT_6X10, Rgb888::new(0xF0, 0xF0, 0xF0));
    let pos = Point::new(x as i32, y as i32);
    let _ = Text::with_baseline(text, pos, style, Baseline::Top).draw(fb);
}

/// Close button rect in screen coords.
fn close_rect(w: &Window) -> (i32, i32, i32, i32) {
    let x1 = w.x + w.w as i32 - CLOSE_SZ - CLOSE_PAD;
    let y1 = w.y + CLOSE_PAD;
    let x2 = x1 + CLOSE_SZ;
    let y2 = y1 + CLOSE_SZ;
    (x1, y1, x2, y2)
}

fn hit_close(w: &Window, x: i32, y: i32) -> bool {
    let (x1, y1, x2, y2) = close_rect(w);
    x >= x1 && x < x2 && y >= y1 && y < y2
}

fn hit_title(w: &Window, x: i32, y: i32) -> bool {
    if !w.has_title_bar() {
        return false;
    }
    x >= w.x && x < w.x + w.w as i32 && y >= w.y && y < w.y + TITLE_H as i32
}

fn draw_close_button(fb: &mut Framebuffer, w: &Window) {
    let (x1, y1, x2, y2) = close_rect(w);
    if x2 <= 0 || y2 <= 0 {
        return;
    }
    let bx = x1.max(0) as u32;
    let by = y1.max(0) as u32;
    let bw = (x2 - x1).max(0) as u32;
    let bh = (y2 - y1).max(0) as u32;
    // background
    fb.fill_rect(bx, by, bw, bh, 0x00C0_4040);
    // X via two diagonals (pixel-ish)
    let x0 = x1 + 3;
    let y0 = y1 + 3;
    let x1b = x2 - 4;
    let y1b = y2 - 4;
    // main diagonal
    let mut px = x0;
    let mut py = y0;
    while px <= x1b && py <= y1b {
        if px >= 0 && py >= 0 {
            fb.put_pixel(px as u32, py as u32, 0x00F0_F0_F0);
            if px + 1 <= x1b {
                fb.put_pixel((px + 1) as u32, py as u32, 0x00F0_F0_F0);
            }
        }
        px += 1;
        py += 1;
    }
    // anti diagonal
    px = x1b;
    py = y0;
    while px >= x0 && py <= y1b {
        if px >= 0 && py >= 0 {
            fb.put_pixel(px as u32, py as u32, 0x00F0_F0_F0);
            if px > x0 {
                fb.put_pixel((px - 1) as u32, py as u32, 0x00F0_F0_F0);
            }
        }
        if px == 0 {
            break;
        }
        px -= 1;
        py += 1;
    }
}


const PENDING_INPUT_CAP: usize = 128;

const INPUT_MOUSE_DOWN: u8 = 1;
const INPUT_MOUSE_UP: u8 = 2;
const INPUT_MOUSE_RIGHT_DOWN: u8 = 3;
const INPUT_MOUSE_RIGHT_UP: u8 = 4;
const INPUT_MOUSE_MOVE: u8 = 5;
const INPUT_MOUSE_WHEEL: u8 = 6;
const INPUT_KEY_DOWN: u8 = 7;
const INPUT_KEY_UP: u8 = 8;

#[derive(Clone, Copy)]
struct PendingInput {
    kind: u8,
    a: i32,
    b: i32,
    c: i32,
}

struct PendingInputSlot {
    kind: AtomicU32,
    a: AtomicU32,
    b: AtomicU32,
    c: AtomicU32,
}

impl PendingInputSlot {
    const fn new() -> Self {
        Self {
            kind: AtomicU32::new(0),
            a: AtomicU32::new(0),
            b: AtomicU32::new(0),
            c: AtomicU32::new(0),
        }
    }

    #[inline]
    fn write(&self, input: PendingInput) {
        self.kind.store(input.kind as u32, Ordering::Relaxed);
        self.a.store(input.a as u32, Ordering::Relaxed);
        self.b.store(input.b as u32, Ordering::Relaxed);
        self.c.store(input.c as u32, Ordering::Relaxed);
    }

    #[inline]
    fn read(&self) -> PendingInput {
        PendingInput {
            kind: self.kind.load(Ordering::Relaxed) as u8,
            a: self.a.load(Ordering::Relaxed) as i32,
            b: self.b.load(Ordering::Relaxed) as i32,
            c: self.c.load(Ordering::Relaxed) as i32,
        }
    }
}

/// IRQ-safe SPSC queue. Keyboard and mouse use separate instances, so each
/// queue has exactly one hardware producer. Consumers are serialized by WM.
///
/// Slot fields are written before the producer publishes tail with Release;
/// the consumer acquires tail before reading them. Only 32-bit atomics are
/// used so the i386 kernel needs no libatomic helpers.
struct PendingInputQueue {
    slots: [PendingInputSlot; PENDING_INPUT_CAP],
    head: AtomicUsize,
    tail: AtomicUsize,
    dropped: AtomicUsize,
}

impl PendingInputQueue {
    const fn new() -> Self {
        Self {
            slots: [const { PendingInputSlot::new() }; PENDING_INPUT_CAP],
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
        }
    }

    #[inline]
    fn push(&self, input: PendingInput) {
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Relaxed);
        let next = (tail + 1) % PENDING_INPUT_CAP;

        if next == head {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }

        self.slots[tail].write(input);
        self.tail.store(next, Ordering::Release);
    }

    #[inline]
    fn pop(&self) -> Option<PendingInput> {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head == tail {
            return None;
        }

        let input = self.slots[head].read();
        self.head
            .store((head + 1) % PENDING_INPUT_CAP, Ordering::Release);
        Some(input)
    }
}

static INPUT_EPOCH: AtomicU32 = AtomicU32::new(1);
static INPUT_FOCUS: AtomicU32 = AtomicU32::new(0);
static KEY_OWNERS: [AtomicU32; 256] = [const { AtomicU32::new(0) }; 256];

static MOUSE_INPUT: PendingInputQueue = PendingInputQueue::new();
static KEY_INPUT: PendingInputQueue = PendingInputQueue::new();

pub static WM: Mutex<Compositor> = Mutex::new(Compositor::empty());

/// Run `f` under kernel CR3 so LFB large-page PDE is present.
#[inline]
fn with_lfb<R>(f: impl FnOnce() -> R) -> R {
    unsafe {
        let kpd = crate::memory::paging::KERNEL_PD_PHYS;
        let mut old: u32;
        core::arch::asm!("mov {}, cr3", out(reg) old);
        if kpd != 0 && old != kpd {
            core::arch::asm!("mov cr3, {}", in(reg) kpd);
        }
        let r = f();
        if kpd != 0 && old != kpd {
            core::arch::asm!("mov cr3, {}", in(reg) old);
        }
        r
    }
}

/// After FB init: clear screen, mark ready. Windows are created by apps.
pub fn init() {
    debugln!("[wm] init");
    let (sw, sh) = {
        let guard = FRAMEBUFFER.lock();
        match guard.as_ref() {
            Some(fb) => (fb.info.width as u32, fb.info.height as u32),
            None => {
                debugln!("[wm] no framebuffer");
                return;
            }
        }
    };

    {
        let mut wm = WM.lock();
        wm.screen_w = sw;
        wm.screen_h = sh;
        wm.bg = 0x0020_2830;
        wm.windows = [None, None, None, None, None, None, None, None];
        wm.next_id = 1;
        wm.next_z = 1;
        wm.drag = None;
        wm.hovered_client = None;
        wm.mouse_capture = None;
        let (cursor_x, cursor_y) = crate::drivers::mouse::position();
        wm.cursor_x = cursor_x;
        wm.cursor_y = cursor_y;
        wm.dirty = None;
        wm.compose();
    }

    WM_READY.store(true, Ordering::SeqCst);
    // Kernel logs stay on E9 — do not use println to FB.
    debugln!("[wm] ready {}x{}", sw, sh);
}

pub fn create_window(
    x: i32,
    y: i32,
    client_w: u32,
    client_h: u32,
    title: &str,
    flags: WindowFlags,
    owner_slot: i8,
) -> Option<u32> {
    // Минимальный размер клиентской области
    if client_w < 40 || client_h < 40 {
        return None;
    }

    let mut title_buf = [0u8; 32];
    let tbytes = title.as_bytes();
    let n = tbytes.len().min(31);
    title_buf[..n].copy_from_slice(&tbytes[..n]);

    // Вычисляем итоговые размеры окна на основе флагов
    let has_title = !flags.is_enable(WindowFlags::FRAMELESS_WINDOW_HINT)
        && flags.is_enable(WindowFlags::WINDOW_TITLE_HINT);

    let total_w = client_w;
    let total_h = client_h + if has_title { TITLE_H } else { 0 };

    with_lfb(|| {
        let mut wm = WM.lock();
        let slot = wm.slot_free()?;

        // Surface создается строго с клиентскими размерами
        let surface = Surface::new(client_w, client_h)?;

        let id = wm.next_id;
        wm.next_id = wm.next_id.wrapping_add(1).max(1);
        let z = wm.next_z;
        wm.next_z = wm.next_z.wrapping_add(1);

        let old_focus_rect = wm
            .windows
            .iter()
            .flatten()
            .find(|win| win.focused)
            .map(|win| win.rect());

        for win in wm.windows.iter_mut().flatten() {
            win.focused = false;
        }

        if let Some(rect) = old_focus_rect {
            wm.mark_dirty(rect);
        }

        let (x, y) = clamp_window_position(wm.screen_w, wm.screen_h, total_w, total_h, x, y);

        wm.windows[slot] = Some(Window {
            id,
            slot_index: slot as u8,
            x,
            y,
            w: total_w, // Сохраняем ОБЩУЮ ширину
            h: total_h, // Сохраняем ОБЩУЮ высоту
            z,
            focused: true,
            visible: true,
            title: title_buf,
            flags,
            surface,
            shared: None,
            owner_slot,
            events: EventQueue::new(),
        });
        wm.mark_window_dirty(id);
        wm.compose_dirty();
        Some(id as u32)
    })
}

pub fn destroy_window(id: u32) -> bool {
    let mut released = None;
    let destroyed = with_lfb(|| {
        let mut wm = WM.lock();
        let id = id as u8;
        for slot in wm.windows.iter_mut() {
            if slot.as_ref().map(|w| w.id) == Some(id) {
                for owner in &POINTER_OWNERS { let _ = owner.compare_exchange(id as u32 + 1, 0, Ordering::AcqRel, Ordering::Relaxed); }
                let mut window = slot.take().unwrap();
                let rect = window.rect();
                released = window.shared.take().map(|shared| (window.owner_slot, shared));
                if wm.hovered_client == Some(id) {
                    wm.hovered_client = None;
                }
                if wm.mouse_capture == Some(id) {
                    wm.mouse_capture = None;
                }
                wm.mark_dirty(rect);
                wm.compose_dirty();
                return true;
            }
        }
        false
    });
    if let Some((owner_slot, shared)) = released {
        release_shared_surfaces(owner_slot, shared);
    }
    destroyed
}

/// Drop every window owned by `owner_slot` (process exit / kill).
pub fn destroy_windows_of(owner_slot: i8) {
    if owner_slot < 0 {
        return;
    }

    let mut released = Vec::new();
    with_lfb(|| {
        let mut wm = WM.lock();
        let mut any = false;
        let mut dirty_rects: [Option<DirtyRect>; MAX_WINDOWS] = [None; MAX_WINDOWS];
        let mut n = 0;
        let hovered = wm.hovered_client;
        let captured = wm.mouse_capture;
        let mut hovered_removed = false;
        let mut capture_removed = false;

        for slot in wm.windows.iter_mut() {
            if slot.as_ref().map(|w| w.owner_slot) == Some(owner_slot) {
                if let Some(mut w) = slot.take() {
                    dirty_rects[n] = Some(w.rect());
                    hovered_removed |= hovered == Some(w.id);
                    capture_removed |= captured == Some(w.id);
                    if let Some(shared) = w.shared.take() {
                        released.push(shared);
                    }
                    n += 1;
                }
                any = true;
            }
        }

        for rect in dirty_rects.iter().take(n).flatten() {
            wm.mark_dirty(*rect);
        }
        if hovered_removed {
            wm.hovered_client = None;
        }
        if capture_removed {
            wm.mouse_capture = None;
        }

        if any {
            wm.drag = None;
            wm.compose_dirty();
        }
    });

    for shared in released {
        release_shared_surfaces(owner_slot, shared);
    }
}

pub fn move_window(id: u32, x: i32, y: i32) -> bool {
    with_lfb(|| {
        let mut wm = WM.lock();
        let id = id as u8;
        let old = wm.find(id).map(|w| w.rect());
        let Some((window_w, window_h)) = wm.find(id).map(|w| (w.w, w.h)) else {
            return false;
        };
        let (x, y) = clamp_window_position(
            wm.screen_w,
            wm.screen_h,
            window_w,
            window_h,
            x,
            y,
        );
        if let Some(w) = wm.find_mut(id) {
            w.x = x;
            w.y = y;
            w.events = EventQueue::new();
            let new_rect = w.rect();
            if let Some(old) = old {
                wm.mark_dirty(old);
            }
            wm.mark_dirty(new_rect);
            wm.compose_dirty();
            true
        } else {
            false
        }
    })
}

pub fn window_info(id: u32) -> Option<WindowInfo> {
    let wm = WM.lock();
    wm.find(id as u8).map(|w| w.info())
}

pub fn map_shared_surfaces(id: u32, current_slot: usize) -> Option<WmSharedInfo> {
    let id8 = id as u8;
    let (slot_index, width, height, owner_slot, old_shared) = {
        let mut wm = WM.lock();
        let w = wm.find_mut(id8)?;
        if w.owner_slot != current_slot as i8 {
            return None;
        }

        if let Some(shared) = w.shared.as_ref() {
            if shared.buffers[0].width == w.surface.width
                && shared.buffers[0].height == w.surface.height
            {
                return Some(shared_info(shared));
            }
        }

        (
            w.slot_index,
            w.surface.width,
            w.surface.height,
            w.owner_slot,
            w.shared.take(),
        )
    };

    if let Some(old) = old_shared {
        release_shared_surfaces(owner_slot, old);
    }

    let first = allocate_shared_buffer(slot_index, 0, width, height)?;
    let second = match allocate_shared_buffer(slot_index, 1, width, height) {
        Some(buffer) => buffer,
        None => {
            free_shared_buffer(first);
            return None;
        }
    };
    let shared = SharedSurfaces {
        buffers: [first, second],
        front: 0,
    };

    if !map_shared_surfaces_into_task(current_slot, &shared) {
        release_shared_surfaces(owner_slot, shared);
        return None;
    }

    let info = shared_info(&shared);
    let mut wm = WM.lock();
    let Some(w) = wm.find_mut(id8) else {
        drop(wm);
        release_shared_surfaces(owner_slot, shared);
        return None;
    };
    if w.owner_slot != owner_slot
        || w.surface.width != width
        || w.surface.height != height
    {
        drop(wm);
        release_shared_surfaces(owner_slot, shared);
        return None;
    }
    w.surface.pixels = Vec::new();
    w.shared = Some(shared);
    Some(info)
}

pub fn present_shared(
    id: u32,
    current_slot: usize,
    buffer_index: usize,
    dirty: Option<WmDirtyRect>,
) -> bool {
    if buffer_index >= 2 {
        return false;
    }

    let id8 = id as u8;
    with_lfb(|| {
        let mut wm = WM.lock();
        drain_pending_input(&mut wm);
        let rect = {
            let Some(w) = wm.find_mut(id8) else {
                return false;
            };
            if w.owner_slot != current_slot as i8 {
                return false;
            }
            let Some(shared) = w.shared.as_mut() else {
                return false;
            };
            if shared.buffers[buffer_index].width != w.surface.width
                || shared.buffers[buffer_index].height != w.surface.height
            {
                return false;
            }

            shared.front = buffer_index;
            match dirty {
                Some(dirty) => (
                    dirty.x,
                    dirty.y,
                    dirty.w.min(w.surface.width.saturating_sub(dirty.x)),
                    dirty.h.min(w.surface.height.saturating_sub(dirty.y)),
                ),
                None => (0, 0, w.surface.width, w.surface.height),
            }
        };

        wm.compose_client_rect(id8, rect.0, rect.1, rect.2, rect.3);
        true
    })
}

/// Copy pixels from user buffer into surface (full client, BGRX 32bpp),
/// then compose only the client area. Client flips never invalidate title/border.
///
/// User buffer is valid under the current task CR3. SYS_WM_FLIP enables IRQs,
/// but timer preemption from ring0 is forbidden, so that CR3 remains stable.
pub fn flip(id: u32, user_pixels: *const u8, len: usize) -> bool {
    let mut partial = None;
    let mut wm = WM.lock();
    drain_pending_input(&mut wm);
    if let Some(w) = wm.find_mut(id as u8) {
        if !user_pixels.is_null() && len > 0 {
            if len == usize::MAX {
                let desc =
                    unsafe { core::ptr::read_unaligned(user_pixels as *const WmFlipRect) };
                w.surface.copy_rect_from_user(
                    desc.pixels,
                    desc.pitch,
                    desc.x,
                    desc.y,
                    desc.w,
                    desc.h,
                );
                partial = Some((desc.x, desc.y, desc.w, desc.h));
            } else {
                w.surface.copy_from_user(user_pixels, len);
            }
        }
        drop(wm);
        with_lfb(|| {
            if let Some((x, y, w, h)) = partial {
                WM.lock().compose_client_rect(id as u8, x, y, w, h);
            } else {
                // A full userspace flip updates only the client surface. The WM
                // decorations are kernel-owned and must stay untouched; marking
                // the whole window dirty caused the title bar/border to flash.
                let wm = WM.lock();
                if let Some(win) = wm.find(id as u8) {
                    wm.compose_client_rect(id as u8, 0, 0, win.surface.width, win.surface.height);
                }
            }
        });
        true
    } else {
        false
    }
}

pub fn focus_window(id: u32) -> bool {
    with_lfb(|| {
        let mut wm = WM.lock();
        let id = id as u8;
        if wm.find(id).is_none() {
            return false;
        }

        let mut dirty = None;
        for w in wm.windows.iter().flatten() {
            if w.focused && w.id != id {
                dirty = Some(w.rect());
                break;
            }
        }

        let new_z = wm.next_z;
        wm.next_z = wm.next_z.wrapping_add(1);
        for w in wm.windows.iter_mut().flatten() {
            let is_target = w.id == id;
            w.focused = is_target;
            if is_target {
                w.z = new_z;
                dirty = Some(match dirty {
                    Some(old) => old.union(w.rect()),
                    None => w.rect(),
                });
            }
        }

        if let Some(rect) = dirty {
            wm.mark_dirty(rect);
        }
        wm.compose_dirty();
        true
    })
}

pub fn screen_size() -> (u32, u32) {
    let wm = WM.lock();
    (wm.screen_w, wm.screen_h)
}

fn hit_resize(w: &Window, x: i32, y: i32) -> bool {
    let gx = w.x + w.w as i32 - RESIZE_SZ;
    let gy = w.y + w.h as i32 - RESIZE_SZ;
    x >= gx && x < w.x + w.w as i32 && y >= gy && y < w.y + w.h as i32
}

fn apply_resize(w: &mut Window, new_w: u32, new_h: u32) {
    let new_w = new_w.clamp(80, 1600);
    // Минимальная высота зависит от наличия заголовка
    let min_h = w.title_height() + 40;
    let new_h = new_h.clamp(min_h, 1200);

    w.w = new_w;
    w.h = new_h;

    let cw = new_w;
    let ch = new_h.saturating_sub(w.title_height());

    if w.surface.width != cw || w.surface.height != ch {
        if let Some(mut surf) = Surface::new(cw, ch) {
            let copy_w = w.surface.width.min(cw) as usize;
            let copy_h = w.surface.height.min(ch) as usize;
            let src_pitch = w.surface.pitch as usize;
            let dst_pitch = surf.pitch as usize;
            let row = copy_w.saturating_mul(4);
            for y in 0..copy_h {
                let s = y.saturating_mul(src_pitch);
                let d = y.saturating_mul(dst_pitch);
                if s + row <= w.surface.pixels.len() && d + row <= surf.pixels.len() {
                    surf.pixels[d..d + row].copy_from_slice(&w.surface.pixels[s..s + row]);
                }
            }
            w.surface = surf;
        }
    }
    w.events.push(WmEvent {
        kind: EV_RESIZE,
        a: w.surface.width as i32,
        b: w.surface.height as i32,
        c: 0,
        d: 0,
    });
}

fn dispatch_pending_locked(wm: &mut Compositor, input: PendingInput) {
    match input.kind {
        INPUT_MOUSE_DOWN => on_mouse_down_locked(wm, input.a, input.b),
        INPUT_MOUSE_UP => on_mouse_up_locked(wm, input.a, input.b),
        INPUT_MOUSE_RIGHT_DOWN => on_mouse_right_down_locked(wm, input.a, input.b),
        INPUT_MOUSE_RIGHT_UP => on_mouse_right_up_locked(wm, input.a, input.b),
        INPUT_MOUSE_MOVE => {
            let old_cursor = wm.cursor_rect();
            wm.cursor_x = input.a;
            wm.cursor_y = input.b;
            on_mouse_move_locked(wm, input.a, input.b);
            wm.redraw_cursor_transition(old_cursor);
        }
        INPUT_MOUSE_WHEEL => on_mouse_wheel_locked(wm, input.a, input.b, input.c),
        INPUT_KEY_DOWN => push_key_locked(wm, true, input.a as u8, input.b as u8, input.c as u8),
        INPUT_KEY_UP => push_key_locked(wm, false, input.a as u8, input.b as u8, input.c as u8),
        _ => {}
    }
}

fn drain_pending_input(wm: &mut Compositor) {
    let mut pending_move = None;
    while let Some(input) = MOUSE_INPUT.pop() {
        if input.kind == INPUT_MOUSE_MOVE {
            pending_move = Some(input);
            continue;
        }
        if let Some(movement) = pending_move.take() {
            dispatch_pending_locked(wm, movement);
        }
        dispatch_pending_locked(wm, input);
    }
    if let Some(movement) = pending_move {
        dispatch_pending_locked(wm, movement);
    }

    publish_input_focus(wm);
    while let Some(input) = KEY_INPUT.pop() {
        dispatch_pending_locked(wm, input);
    }
}

#[inline]
fn try_drain_pending_input() {
    if let Some(mut wm) = WM.try_lock() {
        drain_pending_input(&mut wm);
    }
}

pub fn on_mouse_down(x: i32, y: i32) {
    MOUSE_INPUT.push(PendingInput { kind: INPUT_MOUSE_DOWN, a: x, b: y, c: 0 });
    try_drain_pending_input();
}

pub fn on_mouse_up(x: i32, y: i32) {
    MOUSE_INPUT.push(PendingInput { kind: INPUT_MOUSE_UP, a: x, b: y, c: 0 });
    try_drain_pending_input();
}

pub fn on_mouse_right_down(x: i32, y: i32) {
    MOUSE_INPUT.push(PendingInput { kind: INPUT_MOUSE_RIGHT_DOWN, a: x, b: y, c: 0 });
    try_drain_pending_input();
}

pub fn on_mouse_right_up(x: i32, y: i32) {
    MOUSE_INPUT.push(PendingInput { kind: INPUT_MOUSE_RIGHT_UP, a: x, b: y, c: 0 });
    try_drain_pending_input();
}

pub fn on_mouse_move(x: i32, y: i32) {
    MOUSE_INPUT.push(PendingInput { kind: INPUT_MOUSE_MOVE, a: x, b: y, c: 0 });
    try_drain_pending_input();
}

pub fn on_mouse_wheel(x: i32, y: i32, delta: i32) {
    if delta == 0 {
        return;
    }
    MOUSE_INPUT.push(PendingInput { kind: INPUT_MOUSE_WHEEL, a: x, b: y, c: delta });
    try_drain_pending_input();
}

pub fn push_key(down: bool, scancode: u8, ch: u8, mods: u8) {
    KEY_INPUT.push(PendingInput {
        kind: if down { INPUT_KEY_DOWN } else { INPUT_KEY_UP },
        a: scancode as i32,
        b: ch as i32,
        c: mods as i32,
    });
    try_drain_pending_input();
}

/// Left button down: close / start title drag / resize / focus.
fn on_mouse_down_locked(wm: &mut Compositor, x: i32, y: i32) {
    wm.mouse_capture = None;
    let ids = wm.sorted_ids();
    for id in ids.iter().rev().flatten() {
        let Some(w) = wm.find(*id) else {
            continue;
        };
        if !w.visible {
            continue;
        }
        let x1 = w.x;
        let y1 = w.y;
        let x2 = w.x + w.w as i32;
        let y2 = w.y + w.h as i32;
        if x < x1 || x >= x2 || y < y1 || y >= y2 {
            continue;
        }

        let target = *id;

        // Closing a window is not the same thing as terminating its owner.
        // A process may own several windows (for example the Rhai IDE and a
        // window created by the script running inside it), so killing the
        // owner here would tear all of them down.  Let the client unwind and
        // destroy this particular window after handling EV_CLOSE.
        if hit_close(w, x, y) {
            if let Some(win) = wm.find_mut(target) {
                win.events.push(WmEvent {
                    kind: EV_CLOSE,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                });
            }
            wm.mouse_capture = None;
            wm.drag = None;
            return;
        }

        if hit_resize(w, x, y) {
            let orig_w = w.w;
            let orig_h = w.h;
            let old_rect = wm.find(target).map(|w| w.rect());
            let old_focus_rect = wm
                .windows
                .iter()
                .flatten()
                .find(|w| w.focused && w.id != target)
                .map(|w| w.rect());

            let new_z = wm.next_z;
            wm.next_z = wm.next_z.wrapping_add(1);
            let mut new_rect = None;
            for win in wm.windows.iter_mut().flatten() {
                let is = win.id == target;
                win.focused = is;
                if is {
                    win.z = new_z;
                    new_rect = Some(win.rect());
                }
            }
            if let Some(r) = old_rect {
                wm.mark_dirty(r);
            }
            if let Some(r) = old_focus_rect {
                wm.mark_dirty(r);
            }
            if let Some(r) = new_rect {
                wm.mark_dirty(r);
            }
            wm.drag = Some(DragState {
                id: target,
                grab_dx: x,
                grab_dy: y,
                kind: 1,
                orig_w,
                orig_h,
            });
            wm.compose_dirty();
            return;
        }

        // Focus + raise + optional client click / title drag
        let old_target_rect = w.rect();
        let old_focus_rect = wm
            .windows
            .iter()
            .flatten()
            .find(|win| win.focused && win.id != target)
            .map(|win| win.rect());

        let target_was_focused = w.focused;

        let in_title = hit_title(w, x, y);
        let cx = x - w.x;
        let cy = y - (w.y + w.title_height() as i32);
        let client_h = w.h.saturating_sub(w.title_height()) as i32;
        let in_client = !in_title && cx >= 0 && cy >= 0 && cx < w.w as i32 && cy < client_h;

        let mut grab_dx = 0;
        let mut grab_dy = 0;
        let mut start_drag = false;

        // Only change focus/Z-order when clicking another window.
        // Clicking the already focused window must not trigger a redraw.
        if !target_was_focused {
            let new_z = wm.next_z;
            wm.next_z = wm.next_z.wrapping_add(1);

            for win in wm.windows.iter_mut().flatten() {
                let is = win.id == target;
                let was = win.focused;

                win.focused = is;

                if is {
                    win.z = new_z;

                    if !was {
                        win.events.push(WmEvent {
                            kind: EV_FOCUS_IN,
                            a: 0,
                            b: 0,
                            c: 0,
                            d: 0,
                        });
                    }
                } else if was {
                    win.events.push(WmEvent {
                        kind: EV_FOCUS_OUT,
                        a: 0,
                        b: 0,
                        c: 0,
                        d: 0,
                    });
                }
            }

            wm.mark_dirty(old_target_rect);

            if let Some(rect) = old_focus_rect {
                wm.mark_dirty(rect);
            }

            if let Some(rect) = wm.find(target).map(|win| win.rect()) {
                wm.mark_dirty(rect);
            }
        }

        // These events are needed regardless of whether focus changed.
        if let Some(win) = wm.find_mut(target) {
            if in_title && !hit_close(win, x, y) {
                grab_dx = x - win.x;
                grab_dy = y - win.y;
                start_drag = true;
            }

            if in_client {
                win.events.push(WmEvent {
                    kind: EV_MOUSE_DOWN,
                    a: cx,
                    b: cy,
                    c: 1,
                    d: 0,
                });
            }
        }

        wm.hovered_client = in_client.then_some(target);
        wm.mouse_capture = in_client.then_some(target);

        if start_drag {
            wm.drag = Some(DragState {
                id: target,
                grab_dx,
                grab_dy,
                kind: 0,
                orig_w: 0,
                orig_h: 0,
            });
        } else {
            wm.drag = None;
        }

        // Redraw only when focus/Z-order actually changed.
        if !target_was_focused {
            wm.compose_dirty();
        }

        return;
    }
    wm.drag = None;
}

/// Right button down. Unlike the primary button it never starts a title drag or
/// resize; it is delivered to the top-most client so userspace can open a
/// context menu. `c=2` is the right-button code in the userspace WM ABI.
fn on_mouse_right_down_locked(wm: &mut Compositor, x: i32, y: i32) {
    let ids = wm.sorted_ids();
    for id in ids.iter().rev().flatten() {
        let Some(w) = wm.find_mut(*id) else {
            continue;
        };
        if !w.visible {
            continue;
        }
        let th = w.title_height() as i32;
        let cx = x - w.x;
        let cy = y - (w.y + th);
        let client_h = w.h.saturating_sub(th as u32) as i32;
        if cx >= 0 && cy >= 0 && cx < w.w as i32 && cy < client_h {
            w.events.push(WmEvent {
                kind: EV_MOUSE_DOWN,
                a: cx,
                b: cy,
                c: 2,
                d: 0,
            });
            return;
        }
        if x >= w.x && x < w.x + w.w as i32 && y >= w.y && y < w.y + w.h as i32 {
            return;
        }
    }
}

/// Right button up. Kept in the ABI even though PopUI currently opens context
/// menus on the down edge.
fn on_mouse_right_up_locked(wm: &mut Compositor, x: i32, y: i32) {
    let ids = wm.sorted_ids();
    for id in ids.iter().rev().flatten() {
        let Some(w) = wm.find_mut(*id) else {
            continue;
        };
        if !w.visible {
            continue;
        }
        let th = w.title_height() as i32;
        let cx = x - w.x;
        let cy = y - (w.y + th);
        let client_h = w.h.saturating_sub(th as u32) as i32;
        if cx >= 0 && cy >= 0 && cx < w.w as i32 && cy < client_h {
            w.events.push(WmEvent {
                kind: EV_MOUSE_UP,
                a: cx,
                b: cy,
                c: 2,
                d: 0,
            });
            return;
        }
        if x >= w.x && x < w.x + w.w as i32 && y >= w.y && y < w.y + w.h as i32 {
            return;
        }
    }
}

/// Pointer move: title drag or client MouseMove.
fn on_mouse_move_locked(wm: &mut Compositor, x: i32, y: i32) {

    if let Some(drag) = wm.drag {
        let id = drag.id;
        if drag.kind == 1 {
            let dw = x - drag.grab_dx;
            let dh = y - drag.grab_dy;
            let (win_x, win_y) = wm.find(id).map(|w| (w.x, w.y)).unwrap_or((0, 0));
            let max_w = wm.screen_w.saturating_sub(win_x.max(0) as u32).max(80);
            let min_h = TITLE_H + 40;
            let max_h = wm
                .screen_h
                .saturating_sub(win_y.max(0) as u32)
                .max(min_h);
            let nw = (drag.orig_w as i32 + dw).clamp(80, max_w as i32) as u32;
            let nh = (drag.orig_h as i32 + dh).clamp(min_h as i32, max_h as i32) as u32;
            let old_rect = wm.find(id).map(|w| w.rect());
            if let Some(w) = wm.find_mut(id) {
                if w.w != nw || w.h != nh {
                    w.w = nw;
                    w.h = nh;
                    let new_rect = w.rect();
                    if let Some(old) = old_rect {
                        wm.mark_dirty(old);
                    }
                    wm.mark_dirty(new_rect);
                    wm.compose_dirty();
                }
            } else {
                wm.drag = None;
            }
            return;
        }
        let nx = x - drag.grab_dx;
        let ny = y - drag.grab_dy;
        let Some((window_w, window_h)) = wm.find(id).map(|w| (w.w, w.h)) else {
            wm.drag = None;
            return;
        };
        let (nx, ny) = clamp_window_position(
            wm.screen_w,
            wm.screen_h,
            window_w,
            window_h,
            nx,
            ny,
        );

        let old_rect = wm.find(id).map(|w| w.rect());
        if let Some(w) = wm.find_mut(id) {
            if w.x != nx || w.y != ny {
                w.x = nx;
                w.y = ny;
                w.events = EventQueue::new(); // очистить stale events
                let new_rect = w.rect();
                if let Some(old) = old_rect {
                    // Do not use the generic clear-first compositor while
                    // dragging. It would expose the background for a frame.
                    wm.compose_move(id, old, new_rect);
                } else {
                    wm.mark_dirty(new_rect);
                    wm.compose_dirty();
                }
            }
        } else {
            wm.drag = None;
        }
        return;
    }

    if let Some(id) = wm.mouse_capture {
        if let Some(w) = wm.find_mut(id) {
            let cx = x - w.x;
            let cy = y - (w.y + w.title_height() as i32);
            w.events.push(WmEvent {
                kind: EV_MOUSE_MOVE,
                a: cx,
                b: cy,
                c: 0,
                d: 0,
            });
        } else {
            wm.mouse_capture = None;
        }
        return;
    }

    let target = wm.client_at(x, y);
    let next_hover = target.map(|(id, _, _)| id);
    if wm.hovered_client != next_hover {
        if let Some(old) = wm.hovered_client {
            if let Some(w) = wm.find_mut(old) {
                w.events.push(WmEvent {
                    kind: EV_MOUSE_LEAVE,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                });
            }
        }
        wm.hovered_client = next_hover;
    }
    if let Some((id, cx, cy)) = target {
        if let Some(w) = wm.find_mut(id) {
            w.events.push(WmEvent {
                kind: EV_MOUSE_MOVE,
                a: cx,
                b: cy,
                c: 0,
                d: 0,
            });
        }
    }
}

/// Left button up: end drag + client MouseUp.
fn on_mouse_up_locked(wm: &mut Compositor, x: i32, y: i32) {
    let finishing = wm.drag.take();
    if let Some(drag) = finishing {
        if drag.kind == 1 {
            let old_rect = wm.find(drag.id).map(|w| w.rect());
            if let Some(w) = wm.find_mut(drag.id) {
                let nw = w.w;
                let nh = w.h;
                apply_resize(w, nw, nh);
                let new_rect = w.rect();
                if let Some(old) = old_rect {
                    wm.mark_dirty(old);
                }
                wm.mark_dirty(new_rect);
            }
            wm.compose_dirty();
        }
    }

    if let Some(id) = wm.mouse_capture.take() {
        if let Some(w) = wm.find_mut(id) {
            let cx = x - w.x;
            let cy = y - (w.y + w.title_height() as i32);
            w.events.push(WmEvent {
                kind: EV_MOUSE_UP,
                a: cx,
                b: cy,
                c: 1,
                d: 0,
            });
        }
        return;
    }

    if let Some((id, cx, cy)) = wm.client_at(x, y) {
        if let Some(w) = wm.find_mut(id) {
            w.events.push(WmEvent {
                kind: EV_MOUSE_UP,
                a: cx,
                b: cy,
                c: 1,
                d: 0,
            });
        }
    }
}

/// Deliver signed wheel steps to the top-most client below the pointer.
fn on_mouse_wheel_locked(wm: &mut Compositor, x: i32, y: i32, delta: i32) {
    if delta == 0 {
        return;
    }
    let Some((id, cx, cy)) = wm.client_at(x, y) else {
        return;
    };
    if let Some(w) = wm.find_mut(id) {
        w.events.push(WmEvent {
            kind: EV_MOUSE_WHEEL,
            a: cx,
            b: cy,
            c: delta,
            d: 0,
        });
    }
}

/// Key to focused window. `mods`: bit0=shift, bit1=ctrl. `ch`=0 if none.
fn push_key_locked(wm: &mut Compositor, down: bool, scancode: u8, ch: u8, mods: u8) {
    for w in wm.windows.iter_mut().flatten() {
        if w.focused && w.visible {
            w.events.push(WmEvent {
                kind: if down { EV_KEY_DOWN } else { EV_KEY_UP },
                a: scancode as i32,
                b: ch as i32,
                c: mods as i32,
                d: 0,
            });
            return;
        }
    }
}

/// Copy up to `max` events into user buffer. Returns count.
pub fn poll_events(id: u32, out: *mut WmEvent, max: usize) -> usize {
    if out.is_null() || max == 0 {
        return 0;
    }
    let mut wm = WM.lock();
    drain_pending_input(&mut wm);
    let Some(w) = wm.find_mut(id as u8) else {
        return 0;
    };
    let mut n = 0;
    while n < max {
        let Some(ev) = w.events.pop() else {
            break;
        };
        unsafe {
            *out.add(n) = ev;
        }
        n += 1;
    }
    n
}

/// Заполняет пользовательский буфер списком окон. Возвращает количество записанных окон.
pub fn window_list(out: *mut WindowListItem, max: usize) -> usize {
    if out.is_null() || max == 0 {
        return 0;
    }

    let wm = WM.lock();
    let mut count = 0;

    for w in wm.windows.iter().flatten() {
        if count >= max {
            break; // Буфер заполнен
        }

        let item = WindowListItem {
            id: w.id,
            x: w.x,
            y: w.y,
            w: w.w,
            h: w.h,
            focused: w.focused as u8,
            visible: w.visible as u8,
            owner_slot: w.owner_slot,
            title: w.title,
        };

        unsafe {
            *out.add(count) = item;
        }
        count += 1;
    }

    count
}

/// Legacy: treat as down (focus).
pub fn on_mouse_click(x: i32, y: i32) {
    on_mouse_down(x, y);
}


pub fn input_epoch() -> u32 { INPUT_EPOCH.load(Ordering::Acquire) }

fn publish_input_focus(wm: &mut Compositor) {
    let focus = wm.windows.iter().flatten().find(|w| w.focused && w.visible).map_or(0, |w| w.id as u32 + 1);
    if INPUT_FOCUS.swap(focus, Ordering::AcqRel) != focus {
        INPUT_EPOCH.fetch_add(1, Ordering::AcqRel);
        release_input_keys(wm);
    }
}
fn release_input_keys(wm: &mut Compositor) {
    for (code, owner) in KEY_OWNERS.iter().enumerate() {
        let id = owner.swap(0, Ordering::AcqRel);
        if id != 0 {
            if let Some(w) = wm.find_mut((id - 1) as u8) {
                w.events.push(WmEvent { kind: EV_KEY_UP, a: (code & 127) as i32, b: 0, c: 0, d: code as i32 });
            }
        }
    }
}
pub fn reset_input() {
    if !is_ready() { return; }
    let mut wm = WM.lock();
    drain_pending_input(&mut wm);
    release_input_keys(&mut wm);
    wm.drag = None; wm.mouse_capture = None;
    for owner in &POINTER_OWNERS { owner.store(0, Ordering::Release); }
    for w in wm.windows.iter_mut().flatten() {
        w.events.push(WmEvent { kind: 13, a: 0, b: 0, c: 0, d: 0 });
    }
}
/// Deliver a physical event and its independent text commit atomically.
pub fn dispatch_input(epoch: u32, code: u32, action: u32, mods: u32, text: &[u8]) {
    if !is_ready() || code >= 256 { return; }
    let mut wm = WM.lock();
    drain_pending_input(&mut wm);
    publish_input_focus(&mut wm);
    let owner = &KEY_OWNERS[code as usize];
    if action == popugos_input::UP {
        let id = owner.swap(0, Ordering::AcqRel);
        if id != 0 {
            if let Some(w) = wm.find_mut((id - 1) as u8) {
                w.events.push(WmEvent { kind: EV_KEY_UP, a: (code & 127) as i32, b: 0, c: mods as i32, d: code as i32 });
            }
        }
        return;
    }
    if epoch != input_epoch() { return; }
    if let Some(w) = wm.windows.iter_mut().flatten().find(|w| w.focused && w.visible) {
        owner.store(w.id as u32 + 1, Ordering::Release);
        w.events.push(WmEvent { kind: EV_KEY_DOWN, a: (code & 127) as i32, b: 0, c: mods as i32,
            d: code as i32 | if action == popugos_input::REPEAT { 1 << 16 } else { 0 } });
        if let Ok(text) = core::str::from_utf8(text) {
            for ch in text.chars().filter(|ch| !ch.is_control()) {
                w.events.push(WmEvent { kind: 12, a: ch as i32, b: 0, c: mods as i32, d: 0 });
            }
        }
    }
}


static POINTER_OWNERS: [AtomicU32; 5] = [const { AtomicU32::new(0) }; 5];
/// Non-primary buttons retain their original recipient through release.
pub fn on_mouse_button(x: i32, y: i32, button: u8, down: bool) {
    if !(2..=5).contains(&button) || !is_ready() { return; }
    let mut wm = WM.lock();
    drain_pending_input(&mut wm);
    let owner = &POINTER_OWNERS[button as usize - 1];
    let target = if down {
        let ids = wm.sorted_ids();
        let mut target = None;
        for id in ids.iter().rev().flatten() {
            let Some(w) = wm.find(*id) else { continue; };
            if w.visible && x >= w.x && y >= w.y && x < w.x + w.w as i32 && y < w.y + w.h as i32 {
                if y >= w.y + w.title_height() as i32 { target = Some(*id); }
                break;
            }
        }
        owner.store(target.map_or(0, |id| id as u32 + 1), Ordering::Release); target
    } else {
        let id = owner.swap(0, Ordering::AcqRel); if id == 0 { None } else { Some((id - 1) as u8) }
    };
    if let Some(w) = target.and_then(|id| wm.find_mut(id)) {
        w.events.push(WmEvent { kind: if down { EV_MOUSE_DOWN } else { EV_MOUSE_UP },
            a: x - w.x, b: y - w.y - w.title_height() as i32, c: button as i32, d: 0 });
    }
}
