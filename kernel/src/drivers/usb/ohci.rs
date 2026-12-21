//! OpenHCI (OHCI) USB 1.1 host controller.
//!
//! One driver for every OHCI chip (ALi M5237 on PCG-C1MAH, QEMU pci-ohci, …).
//! Detected by PCI class 0C:03:10, not by vendor id.
//!
//! ALi/ULi M5237 quirk: never touch HcFmInterval — the chip hard-locks.

use crate::memory::resources::{
    DmaBuffer, ResourceKind, dma_alloc_for, dma_free, reserve_and_ioremap,
};
use crate::pci::class::{class, subclass};
use crate::pci::device::PciDevice;
use crate::pci::{self};
use crate::println;
use crate::sync::mutex::Mutex;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ptr::{addr_of_mut, read_volatile, write_volatile};
use core::sync::atomic::{AtomicU32, Ordering};

// ——— PCI ———
const PROG_IF_OHCI: u8 = 0x10;
const ALI_VENDOR: u16 = 0x10B9;
const ALI_M5237: u16 = 0x5237;

// ——— Operational registers ———
const HC_REVISION: usize = 0x00;
const HC_CONTROL: usize = 0x04;
const HC_CMDSTATUS: usize = 0x08;
const HC_INTSTATUS: usize = 0x0C;
const HC_INTEN: usize = 0x10;
const HC_INTDIS: usize = 0x14;
const HC_HCCA: usize = 0x18;
const HC_CONTROLHEADED: usize = 0x20;
const HC_CONTROLCURRENTED: usize = 0x24;
const HC_BULKHEADED: usize = 0x28;
const HC_BULKCURRENTED: usize = 0x2C;
const HC_DONEHEAD: usize = 0x30;
const HC_FMINTERVAL: usize = 0x34;
const HC_FMREMAINING: usize = 0x38;
const HC_FMNUMBER: usize = 0x3C;
const HC_PERIODICSTART: usize = 0x40;
const HC_LSTHRESH: usize = 0x44;
const HC_RHDESCA: usize = 0x48;
const HC_RHSTATUS: usize = 0x50;
const HC_RHPORTSTATUS: usize = 0x54;

// HcControl
const CTRL_CBSR: u32 = 3 << 0;
const CTRL_PLE: u32 = 1 << 2;
const CTRL_CLE: u32 = 1 << 4;
const CTRL_BLE: u32 = 1 << 5;
const CTRL_HCFS_RESET: u32 = 0 << 6;
const CTRL_HCFS_OPERATIONAL: u32 = 2 << 6;
const CTRL_HCFS_MASK: u32 = 3 << 6;
const CTRL_IR: u32 = 1 << 8;
const CTRL_RWC: u32 = 1 << 9;

// HcCommandStatus
const CMD_HCR: u32 = 1 << 0;
const CMD_CLF: u32 = 1 << 1;
const CMD_BLF: u32 = 1 << 2;
const CMD_OCR: u32 = 1 << 3;

// HcInterruptStatus / Enable
const INTR_WDH: u32 = 1 << 1;
const INTR_RHSC: u32 = 1 << 6;
const INTR_OC: u32 = 1 << 30;
const INTR_MIE: u32 = 1 << 31;

// Root hub port
const PS_CCS: u32 = 1 << 0;
const PS_PES: u32 = 1 << 1;
const PS_PRS: u32 = 1 << 4;
const PS_PPS: u32 = 1 << 8;
const PS_LSDA: u32 = 1 << 9;
const PS_CSC: u32 = 1 << 16;
const PS_PESC: u32 = 1 << 17;
const PS_PRSC: u32 = 1 << 20;

// HcRhStatus
const RHS_LPSC: u32 = 1 << 16;

// TD condition / direction
const TD_CC_SHIFT: u32 = 28;
// OHCI CC=0xF means "Not Accessed". 0xE is reserved for HCD use and
// must not be used as the hardware-owned initial TD condition code.
const TD_CC_NOT_ACCESSED: u32 = 15;
const TD_DP_SETUP: u32 = 0 << 19;
const TD_DP_OUT: u32 = 1 << 19;
const TD_DP_IN: u32 = 2 << 19;
const TD_T_DATA0: u32 = 2 << 24;
const TD_T_DATA1: u32 = 3 << 24;
const TD_DI_NONE: u32 = 7 << 21;
const TD_R: u32 = 1 << 18;

const ED_SKIP: u32 = 1 << 14;
const ED_LOWSPEED: u32 = 1 << 13;

fn ed_flags(addr: u8, ep: u8, mps: u16, ls: bool) -> u32 {
    (addr as u32) | ((ep as u32) << 7) | ((mps as u32) << 16) | if ls { ED_LOWSPEED } else { 0 }
}

fn td_toggle(data1: bool) -> u32 {
    if data1 { TD_T_DATA1 } else { TD_T_DATA0 }
}

/// DATA0/1 per (addr, ep). Bulk/interrupt only — control toggle is fixed by spec.
static TOGGLE: Mutex<[u8; 128]> = Mutex::new([0; 128]);

fn toggle_of(addr: u8, ep: u8) -> bool {
    let i = ((addr as usize) & 0x7F);
    TOGGLE.lock()[i] & (1 << (ep & 7)) != 0
}

fn set_toggle(addr: u8, ep: u8, data1: bool) {
    let i = ((addr as usize) & 0x7F);
    let bit = 1u8 << (ep & 7);
    let mut g = TOGGLE.lock();
    if data1 {
        g[i] |= bit;
    } else {
        g[i] &= !bit;
    }
}

static NEXT_ADDR: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(1);

pub fn alloc_addr() -> u8 {
    NEXT_ADDR
        .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
        .max(1)
}

static EP0_MPS: Mutex<[u16; 128]> = Mutex::new([8; 128]);
static EP0_LS: Mutex<[u8; 128]> = Mutex::new([0; 128]);

fn ep0_mps(addr: u8) -> u16 {
    EP0_MPS.lock()[addr as usize].max(8)
}
fn ep0_ls(addr: u8) -> bool {
    EP0_LS.lock()[addr as usize] != 0
}
fn set_ep0(addr: u8, mps: u16, ls: bool) {
    EP0_MPS.lock()[addr as usize] = mps.max(8);
    EP0_LS.lock()[addr as usize] = if ls { 1 } else { 0 };
}

#[repr(C, align(256))]
struct Hcca {
    int_table: [u32; 32],
    frame_number: u16,
    pad: u16,
    done_head: u32,
    reserved: [u8; 120],
}

/// Endpoint Descriptor — 16-byte aligned, physical pointer for the HC.
#[repr(C, align(16))]
struct Ed {
    flags: u32,
    tail_td: u32,
    head_td: u32,
    next_ed: u32,
}

/// Transfer Descriptor.
#[repr(C, align(16))]
struct Td {
    flags: u32,
    cbp: u32,
    next_td: u32,
    be: u32,
}

impl Td {
    fn cc(&self) -> u32 {
        (unsafe { read_volatile(&self.flags) }) >> TD_CC_SHIFT
    }
}

/// HCCA must be 256-aligned; ED/TD 16-aligned. Heap Box does not guarantee that.
#[repr(C, align(4096))]
struct DmaPage {
    hcca: Hcca,
    ed: Ed,
    dummy: Td,
    setup_td: Td,
    data_td: Td,
    status_td: Td,
    setup: [u8; 8],
    data: [u8; 512],
}

const fn empty_td() -> Td {
    Td {
        flags: 0,
        cbp: 0,
        next_td: 0,
        be: 0,
    }
}
const fn empty_ed() -> Ed {
    Ed {
        flags: 0,
        tail_td: 0,
        head_td: 0,
        next_ed: 0,
    }
}
const fn empty_hcca() -> Hcca {
    Hcca {
        int_table: [0; 32],
        frame_number: 0,
        pad: 0,
        done_head: 0,
        reserved: [0; 120],
    }
}

#[repr(C, align(16))]
struct BulkDma {
    ed: Ed,
    td: [Td; 2],
}

#[repr(C, align(16))]
struct InterruptDma {
    ed: Ed,
    td: Td,
    dummy: Td,
}

/// Persistent bulk endpoint state. OHCI expects bulk EDs to remain scheduled;
/// individual TDs are queued behind the endpoint's dummy tail.  The ED and both
/// TD slots live in one centrally-owned DMA allocation.
struct BulkEp {
    mmio: usize,
    addr: u8,
    ep: u8,
    dma: DmaBuffer,
    ed: *mut Ed,
    ed_phys: u32,
    dummy: *mut Td,
    dummy_phys: u32,
    spare: *mut Td,
    spare_phys: u32,
}

unsafe impl Send for BulkEp {}
unsafe impl Sync for BulkEp {}

static BULK_EPS: Mutex<Vec<BulkEp>> = Mutex::new(Vec::new());

/// Persistent interrupt-IN endpoints. An idle keyboard may NAK indefinitely;
/// it must never make the CPU wait in the synchronous transfer helper.
struct InputEp {
    hc: Ohci, addr: u8, iface: u8, device: usize, protocol: u8,
    descriptors: DmaBuffer, data: DmaBuffer,
    ed: *mut Ed, td: *mut Td, dummy: *mut Td,
    ed_phys: u32, td_phys: u32, dummy_phys: u32, len: usize,
}
unsafe impl Send for InputEp {}
unsafe impl Sync for InputEp {}
static INPUT_EPS: Mutex<Vec<InputEp>> = Mutex::new(Vec::new());

impl Ohci {
    pub fn input_endpoint(&self, addr: u8, iface: u8, ep: u8, mps: u16,
        device: usize, protocol: u8) -> Result<(), &'static str> {
        let len = if protocol == 1 { 8 } else { 3 };
        if mps < len as u16 { return Err("HID boot endpoint too small"); }
        let descriptors = dma_alloc_for("HID descriptors", core::mem::size_of::<InterruptDma>(),
            core::mem::align_of::<InterruptDma>(), u32::MAX as u64).map_err(|_| "HID descriptor DMA")?;
        let data = match dma_alloc_for("HID report", len, 16, u32::MAX as u64) {
            Ok(data) => data, Err(_) => { let _ = dma_free(descriptors); return Err("HID report DMA"); }
        };
        let block = descriptors.as_mut_ptr() as *mut InterruptDma;
        let (ed, td, dummy) = unsafe { (addr_of_mut!((*block).ed), addr_of_mut!((*block).td), addr_of_mut!((*block).dummy)) };
        let ed_phys = descriptors.phys_of(ed.cast(), core::mem::size_of::<Ed>()).unwrap().0;
        let td_phys = descriptors.phys_of(td.cast(), core::mem::size_of::<Td>()).unwrap().0;
        let dummy_phys = descriptors.phys_of(dummy.cast(), core::mem::size_of::<Td>()).unwrap().0;
        let mut eps = INPUT_EPS.lock();
        let next = eps.iter().find(|e| e.hc.mmio == self.mmio).map_or(0, |e| e.ed_phys);
        unsafe {
            write_volatile(dummy, Td { flags: TD_CC_NOT_ACCESSED << TD_CC_SHIFT, cbp: 0, next_td: 0, be: 0 });
            write_volatile(td, Td { flags: (TD_CC_NOT_ACCESSED << TD_CC_SHIFT) | TD_DP_IN | TD_T_DATA0 | TD_DI_NONE | TD_R,
                cbp: data.phys.0, next_td: dummy_phys, be: data.phys.0 + len as u32 - 1 });
            write_volatile(ed, Ed { flags: ed_flags(addr, ep, mps, ep0_ls(addr)), tail_td: dummy_phys, head_td: td_phys, next_ed: next });
        }
        eps.insert(0, InputEp { hc: *self, addr, iface, device, protocol, descriptors, data,
            ed, td, dummy, ed_phys, td_phys, dummy_phys, len });
        core::sync::atomic::fence(Ordering::SeqCst);
        unsafe { for slot in &mut (*self.hcca).int_table { write_volatile(slot, ed_phys); } }
        self.w32(HC_CONTROL, self.r32(HC_CONTROL) | CTRL_PLE);
        Ok(())
    }

    pub fn remove_input_endpoint(&self, addr: u8, iface: u8) {
        let mut eps = INPUT_EPS.lock();
        for e in eps.iter().filter(|e| e.hc.mmio == self.mmio && e.addr == addr && e.iface == iface) {
            unsafe { write_volatile(addr_of_mut!((*e.ed).flags), read_volatile(addr_of_mut!((*e.ed).flags)) | ED_SKIP); }
        }
        // The controller may already be walking this frame's periodic list.
        // On a stuck controller retain DMA rather than free memory still owned
        // by hardware; the skipped endpoint cannot deliver further input.
        if self.wait_frames(2).is_err() { return; }
        let mut removed = Vec::new();
        let mut i = 0;
        while i < eps.len() {
            if eps[i].hc.mmio == self.mmio && eps[i].addr == addr && eps[i].iface == iface { removed.push(eps.remove(i)); }
            else { i += 1; }
        }
        let mut next = 0;
        for e in eps.iter().rev().filter(|e| e.hc.mmio == self.mmio) {
            unsafe { write_volatile(addr_of_mut!((*e.ed).next_ed), next); } next = e.ed_phys;
        }
        unsafe { for slot in &mut (*self.hcca).int_table { write_volatile(slot, next); } }
        if self.wait_frames(2).is_err() { return; }
        for e in removed { let _ = dma_free(e.data); let _ = dma_free(e.descriptors); }
    }
}

pub fn poll_input() {
    let Some(mut eps) = INPUT_EPS.try_lock() else { return; };
    for e in eps.iter_mut() {
        let flags = unsafe { read_volatile(addr_of_mut!((*e.td).flags)) };
        let cc = flags >> TD_CC_SHIFT;
        if cc == TD_CC_NOT_ACCESSED { continue; }
        core::sync::atomic::fence(Ordering::Acquire);
        let mut report = [0u8; 8];
        let cbp = unsafe { read_volatile(addr_of_mut!((*e.td).cbp)) };
        let len = if cbp == 0 { e.len } else { cbp.saturating_sub(e.data.phys.0).min(e.len as u32) as usize };
        if cc == 0 || cc == 9 {
            unsafe { core::ptr::copy_nonoverlapping(e.data.as_mut_ptr(), report.as_mut_ptr(), len); }
            super::hid::report(e.device, e.protocol, &report[..len]);
        } else { super::hid::reset(e.device); }
        // Append a fresh TD at the old dummy tail; preserve the ED toggle carry.
        unsafe {
            write_volatile(e.dummy, Td { flags: (TD_CC_NOT_ACCESSED << TD_CC_SHIFT) | TD_DP_IN | TD_DI_NONE | TD_R,
                cbp: e.data.phys.0, next_td: e.td_phys, be: e.data.phys.0 + e.len as u32 - 1 });
            write_volatile(e.td, Td { flags: TD_CC_NOT_ACCESSED << TD_CC_SHIFT, cbp: 0, next_td: 0, be: 0 });
            let carry = read_volatile(addr_of_mut!((*e.ed).head_td)) & 2;
            write_volatile(addr_of_mut!((*e.ed).head_td), e.dummy_phys | carry);
            core::sync::atomic::fence(Ordering::Release);
            write_volatile(addr_of_mut!((*e.ed).tail_td), e.td_phys);
        }
        core::mem::swap(&mut e.td, &mut e.dummy);
        core::mem::swap(&mut e.td_phys, &mut e.dummy_phys);
    }
}

const FI_DEFAULT: u32 = 0x2EDF;
const FSMPS_DEFAULT: u32 = 0x2778;
const PERIODIC_START: u32 = 0x2A2F;

fn spin_ms(ms: u32) {
    for _ in 0..ms {
        for _ in 0..30_000 {
            core::hint::spin_loop();
        }
    }
}

#[derive(Copy, Clone)]
pub struct Ohci {
    pub(crate) mmio: usize,
    irq: u8,
    vendor: u16,
    device: u16,
    instance: u8,
    skip_fminterval: bool,
    nports: u8,
    port_ls: u16,
    hcca: *mut Hcca,
    hcca_phys: u32,
}

unsafe impl Send for Ohci {}
unsafe impl Sync for Ohci {}

pub(crate) static CONTROLLERS: Mutex<Vec<Ohci>> = Mutex::new(Vec::new());
/// Owns the physical DMA pages referenced by the lightweight/copyable Ohci handles.
static CONTROLLER_DMA: Mutex<Vec<DmaBuffer>> = Mutex::new(Vec::new());
static OHCI_INSTANCE: AtomicU32 = AtomicU32::new(0);

// USB transfers in this HCD are already completion-polled. On the C1M
// generation IRQ9 is a heavily shared legacy PCI INTx line (CardBus, USB,
// audio, etc.), while this kernel currently has one IDT handler per vector.
// Root-hub state is therefore polled from idle. Keep the divider small: at
// 200 Hz PIT this is roughly 20 root-hub polls/sec when idle runs every tick.
static ROOT_HUB_POLL_DIV: AtomicU32 = AtomicU32::new(0);
// One bit per root-hub port (16 bits reserved per controller). A failed
// enumeration is latched until the device is physically disconnected, so a
// fast PIT cannot hammer a broken/slow real controller with repeated resets.
static ENUM_FAIL_MASK: AtomicU32 = AtomicU32::new(0);

impl Ohci {
    fn dma_page_phys(&self, ptr: *const u8, len: usize) -> Result<u32, &'static str> {
        let base = self.hcca as usize;
        let addr = ptr as usize;
        let offset = addr
            .checked_sub(base)
            .ok_or("OHCI: DMA pointer below page")?;
        let end = offset
            .checked_add(len)
            .ok_or("OHCI: DMA pointer range overflow")?;
        if end > core::mem::size_of::<DmaPage>() {
            return Err("OHCI: DMA pointer outside controller page");
        }
        self.hcca_phys
            .checked_add(offset as u32)
            .ok_or("OHCI: DMA physical address overflow")
    }

    fn r32(&self, off: usize) -> u32 {
        unsafe { read_volatile((self.mmio + off) as *const u32) }
    }

    fn w32(&self, off: usize, val: u32) {
        unsafe { write_volatile((self.mmio + off) as *mut u32, val) }
    }

    /// OHCI frame number advances once per USB frame (~1 ms) while HCFS is
    /// OPERATIONAL. Use it for USB protocol timing instead of CPU-speed based
    /// spin loops; this stays correct on both QEMU and the slow C1M Crusoe and
    /// does not depend on the PIT frequency.
    #[inline]
    fn frame_number(&self) -> u16 {
        (self.r32(HC_FMNUMBER) & 0xffff) as u16
    }

    #[inline]
    fn frames_since(&self, start: u16) -> u16 {
        self.frame_number().wrapping_sub(start)
    }

    /// Guard frame-clock based waits against a wedged host controller. A
    /// healthy OHCI advances HcFmNumber every 1 ms; if the value remains
    /// unchanged for a very large number of MMIO polls, no frame-based timeout
    /// can ever expire on its own.
    #[inline]
    fn frame_clock_alive(&self, last: &mut u16, stagnant_polls: &mut u32) -> bool {
        const MAX_STAGNANT_POLLS: u32 = 1_000_000;
        let now = self.frame_number();
        if now != *last {
            *last = now;
            *stagnant_polls = 0;
            true
        } else {
            *stagnant_polls = (*stagnant_polls).saturating_add(1);
            *stagnant_polls < MAX_STAGNANT_POLLS
        }
    }

    fn wait_frames(&self, frames: u16) -> Result<(), &'static str> {
        if frames == 0 {
            return Ok(());
        }
        let start = self.frame_number();
        let mut last = start;
        let mut stagnant_polls = 0u32;
        while self.frames_since(start) < frames {
            if !self.frame_clock_alive(&mut last, &mut stagnant_polls) {
                return Err("OHCI: frame counter stalled");
            }
            core::hint::spin_loop();
        }
        Ok(())
    }

    fn port_status(&self, port: u8) -> u32 {
        self.r32(HC_RHPORTSTATUS + (port as usize) * 4)
    }

    fn write_port(&self, port: u8, val: u32) {
        self.w32(HC_RHPORTSTATUS + (port as usize) * 4, val);
    }

    #[inline]
    fn enum_fail_bit(&self, port: u8) -> u32 {
        let slot = (self.instance as u32).min(1);
        1u32 << (slot * 16 + (port as u32 & 0x0f))
    }

    fn map_bar(phys: u32, size: u32) -> Result<usize, &'static str> {
        let map_size = size.max(0x1000);
        let virt = reserve_and_ioremap(
            phys as u64,
            map_size as usize,
            ResourceKind::Mmio,
            "ohci-mmio",
        )
        .map_err(|_| "OHCI: MMIO resource/map failed")?;
        Ok(virt.0 as usize)
    }

    pub fn probe(dev: &PciDevice) -> Result<Self, &'static str> {
        let bar = dev
            .bars
            .iter()
            .find(|b| b.is_memory())
            .and_then(|b| b.address())
            .ok_or("OHCI: no MMIO BAR")?;

        // OHCI uses MMIO + DMA; it does not need PCI I/O-space decoding.
        // Keep firmware's other command bits and enable only Memory + BusMaster.
        let cmd_before = dev.read_u16(0x04);
        dev.write_u16(0x04, cmd_before | 0x0006);
        let mmio = Self::map_bar(
            bar,
            dev.bars
                .iter()
                .find(|b| b.is_memory())
                .map(|b| b.size())
                .unwrap_or(0x1000),
        )?;

        let skip_fminterval = dev.vendor_id == ALI_VENDOR && dev.device_id == ALI_M5237;
        let instance = OHCI_INSTANCE.fetch_add(1, Ordering::Relaxed) as u8;

        // OHCI bus-master pointers are 32-bit. Allocate the complete HCCA/ED/TD
        // working page through the central DMA allocator instead of relying on
        // a static kernel object and virt-KERNEL_OFFSET arithmetic.
        let dma = dma_alloc_for(
            "ohci HCCA/ED/TD",
            core::mem::size_of::<DmaPage>(),
            core::mem::align_of::<DmaPage>(),
            u32::MAX as u64,
        )
        .map_err(|_| "OHCI: DMA allocation failed")?;
        let page = dma.virt.0 as *mut DmaPage;
        unsafe {
            core::ptr::write(
                page,
                DmaPage {
                    hcca: empty_hcca(),
                    ed: empty_ed(),
                    dummy: empty_td(),
                    setup_td: empty_td(),
                    data_td: empty_td(),
                    status_td: empty_td(),
                    setup: [0; 8],
                    data: [0; 512],
                },
            );
        }
        let hcca = unsafe { &mut (*page).hcca as *mut Hcca };
        let hcca_phys = dma.phys.0;
        CONTROLLER_DMA.lock().push(dma);

        Ok(Self {
            mmio,
            irq: dev.interrupt_line,
            vendor: dev.vendor_id,
            device: dev.device_id,
            instance,
            skip_fminterval,
            nports: 0,
            port_ls: 0,
            hcca,
            hcca_phys,
        })
    }

    /// Reset HC, take it from SMM, go operational, power ports.
    pub fn start(&mut self) -> Result<(), &'static str> {
        let rev = self.r32(HC_REVISION) & 0xFF;
        println!(
            "[ohci] {:04x}:{:04x} mmio=0x{:08x} irq={} rev=0x{:02x}{}",
            self.vendor,
            self.device,
            self.mmio,
            self.irq,
            rev,
            if self.skip_fminterval {
                " (ALi M5237, skip FmInterval)"
            } else {
                ""
            }
        );

        let mut ctrl = self.r32(HC_CONTROL);

        // OHCI ownership handoff.  IR means interrupts are routed to SMM/BIOS;
        // software must request ownership through HcCommandStatus.OCR and wait
        // for firmware to clear IR.  Clearing IR directly in HcControl is not
        // the OHCI handoff protocol and is particularly unsafe on old ALi parts.
        if ctrl & CTRL_IR != 0 {
            self.w32(HC_INTDIS, 0xFFFF_FFFF);
            self.w32(HC_INTEN, INTR_OC);
            self.w32(HC_CMDSTATUS, CMD_OCR);

            let mut released = false;
            for _ in 0..500 {
                ctrl = self.r32(HC_CONTROL);
                if ctrl & CTRL_IR == 0 {
                    released = true;
                    break;
                }
                spin_ms(10);
            }
            self.w32(HC_INTDIS, INTR_OC | INTR_MIE);
            if !released {
                // FreeBSD/NetBSD-style recovery: old firmware can ignore OCR.
                // Continue with a controller reset instead of leaving IR/SMM
                // routing active when the kernel later executes STI.
                println!("[ohci] SMM did not release HC; forcing reset path");
            }
        }

        // Keep all HC interrupt sources disabled during reset and initial port
        // enumeration.  This prevents a stale RHSC from becoming the very first
        // interrupt immediately after the kernel executes STI.
        self.w32(HC_INTDIS, 0xFFFF_FFFF);
        self.w32(HC_INTSTATUS, 0xFFFF_FFFF);

        ctrl = self.r32(HC_CONTROL);
        let rwc = ctrl & CTRL_RWC;
        let old_hcfs = ctrl & CTRL_HCFS_MASK;

        // ALi/ULi M5237 is special in two independent ways:
        //   1) touching HcFmInterval can wedge the whole machine;
        //   2) rev03 parts are historically fragile around HCR itself.
        //
        // More importantly for this Sony, HCR would force us to reconstruct
        // frame-scheduler state that we are forbidden to read back safely.
        // Preserve firmware's FmInterval/FSMPS/PeriodicStart/LSThreshold and do
        // only a USB bus reset. This keeps the BIOS-programmed non-periodic
        // budget intact while still returning devices to the default state.
        if self.skip_fminterval {
            self.w32(HC_CONTROL, rwc | CTRL_HCFS_RESET);
            let _ = self.r32(HC_CONTROL); // flush RESET write
            spin_ms(50);

            unsafe {
                core::ptr::write_bytes(self.hcca as *mut u8, 0, core::mem::size_of::<Hcca>());
            }
            self.w32(HC_CONTROLHEADED, 0);
            self.w32(HC_CONTROLCURRENTED, 0);
            self.w32(HC_BULKHEADED, 0);
            self.w32(HC_BULKCURRENTED, 0);
            self.w32(HC_HCCA, self.hcca_phys);
            core::sync::atomic::fence(Ordering::SeqCst);
            self.w32(HC_CONTROL, CTRL_HCFS_OPERATIONAL | CTRL_CBSR | rwc);
            let _ = self.r32(HC_CONTROL);
        } else {
            if old_hcfs != CTRL_HCFS_RESET {
                self.w32(HC_CONTROL, rwc | CTRL_HCFS_RESET);
                let _ = self.r32(HC_CONTROL);
                spin_ms(50);
            }

            self.w32(HC_CMDSTATUS, CMD_HCR);
            for _ in 0..1000 {
                if self.r32(HC_CMDSTATUS) & CMD_HCR == 0 {
                    break;
                }
                spin_ms(1);
            }
            if self.r32(HC_CMDSTATUS) & CMD_HCR != 0 {
                return Err("OHCI: HCR stuck");
            }
            let fi = self.r32(HC_FMINTERVAL);
            let mut interval = fi & 0x3FFF;
            let mut fsmps = (fi >> 16) & 0x7FFF;
            if interval < 0x1000 {
                interval = FI_DEFAULT;
            }
            if fsmps < 0x1000 {
                fsmps = FSMPS_DEFAULT;
            }
            self.w32(HC_FMINTERVAL, interval | (fsmps << 16) | (1 << 31));

            self.w32(HC_PERIODICSTART, PERIODIC_START);
            self.w32(HC_LSTHRESH, 0x0628);

            self.w32(HC_HCCA, self.hcca_phys);
            self.w32(HC_CONTROLHEADED, 0);
            self.w32(HC_CONTROLCURRENTED, 0);
            self.w32(HC_BULKHEADED, 0);
            self.w32(HC_BULKCURRENTED, 0);

            self.w32(HC_CONTROL, CTRL_HCFS_OPERATIONAL | CTRL_CBSR | rwc);
            spin_ms(10);
        }

        // A controller that entered OPERATIONAL must advance HcFmNumber. If
        // the clock never starts, every later frame-based USB timeout would
        // otherwise become an infinite loop on old hardware.
        self.wait_frames(2)?;

        // Global power on root-hub ports. HcRhDescriptorA.POTPGT tells the
        // HCD how long a newly powered port needs before it may be accessed;
        // the field is in 2 ms units. Real southbridges can need much longer
        // than QEMU, so do not hard-code one short delay for every controller.
        self.w32(HC_RHSTATUS, RHS_LPSC);
        let _ = self.r32(HC_RHSTATUS); // flush posted PCI write
        let desca = self.r32(HC_RHDESCA);
        let potpgt_ms = ((desca >> 24) & 0xFF) * 2;
        spin_ms(potpgt_ms.max(20));

        self.nports = (desca & 0xFF) as u8;
        if self.nports == 0 || self.nports > 15 {
            self.nports = 2;
        }

        // Power + ack leftover port-change bits.
        for p in 0..self.nports {
            self.write_port(p, PS_PPS);
            let s = self.port_status(p);
            self.write_port(p, s & 0xFFFF_0000);
            if s & PS_CCS != 0 {
                println!(
                    "[ohci] port {} connected{}",
                    p + 1,
                    if s & PS_LSDA != 0 { " (LS)" } else { " (FS)" }
                );
            }
        }
        Ok(())
    }

    pub fn reset_port(&self, port: u8) -> Result<bool, &'static str> {
        if port >= self.nports {
            return Err("OHCI: bad port");
        }
        let s = self.port_status(port);
        if s & PS_CCS == 0 {
            return Ok(false);
        }

        self.write_port(port, PS_PRS);
        let reset_start = self.frame_number();
        let mut reset_last_frame = reset_start;
        let mut reset_stagnant_polls = 0u32;
        let mut reset_done = false;
        while self.frames_since(reset_start) < 100 {
            if self.port_status(port) & PS_PRSC != 0 {
                reset_done = true;
                break;
            }
            if !self.frame_clock_alive(&mut reset_last_frame, &mut reset_stagnant_polls) {
                break;
            }
            core::hint::spin_loop();
        }
        if !reset_done {
            return Err("OHCI: port reset timeout");
        }

        self.write_port(port, PS_PRSC | PS_CSC | PS_PESC);
        self.write_port(port, PS_PES);
        // USB requires recovery time after reset before address-0 traffic.
        self.wait_frames(10)?;

        let s = self.port_status(port);
        Ok(s & PS_PES != 0 && s & PS_CCS != 0)
    }

    pub fn port_low_speed(&self, port: u8) -> bool {
        self.port_status(port) & PS_LSDA != 0
    }

    /// Control transfer on ep0 of `addr` (0 during default state).
    pub fn control(
        &self,
        addr: u8,
        setup: &[u8; 8],
        data: &mut [u8],
        in_dir: bool,
    ) -> Result<usize, &'static str> {
        self.control_ex(addr, setup, data, in_dir, ep0_mps(addr), ep0_ls(addr))
    }

    pub fn control_ex(
        &self,
        addr: u8,
        setup: &[u8; 8],
        data: &mut [u8],
        in_dir: bool,
        mps: u16,
        ls: bool,
    ) -> Result<usize, &'static str> {
        if data.len() > 256 {
            return Err("OHCI: control data > 256");
        }
        // Use the controller's permanently allocated, physically contiguous
        // DMA page for EP0. This avoids handing real OHCI hardware a mixture of
        // heap objects and an idle-task stack buffer. QEMU tolerates that model,
        // but old PCI OHCI parts are much happier when the complete control
        // transaction lives in one stable DMA page.
        let dma = unsafe { &mut *(self.hcca as *mut DmaPage) };

        dma.setup.copy_from_slice(setup);
        if data.is_empty() {
            dma.data[..1].fill(0);
        } else if in_dir {
            dma.data[..data.len()].fill(0);
        } else {
            dma.data[..data.len()].copy_from_slice(data);
        }

        let ed_phys = self.dma_page_phys(
            (&dma.ed as *const Ed).cast::<u8>(),
            core::mem::size_of::<Ed>(),
        )?;
        let dummy_phys = self.dma_page_phys(
            (&dma.dummy as *const Td).cast::<u8>(),
            core::mem::size_of::<Td>(),
        )?;
        let setup_td_phys = self.dma_page_phys(
            (&dma.setup_td as *const Td).cast::<u8>(),
            core::mem::size_of::<Td>(),
        )?;
        let data_td_phys = self.dma_page_phys(
            (&dma.data_td as *const Td).cast::<u8>(),
            core::mem::size_of::<Td>(),
        )?;
        let status_td_phys = self.dma_page_phys(
            (&dma.status_td as *const Td).cast::<u8>(),
            core::mem::size_of::<Td>(),
        )?;
        let setup_phys = self.dma_page_phys(dma.setup.as_ptr(), dma.setup.len())?;
        let data_phys = self.dma_page_phys(dma.data.as_ptr(), dma.data.len())?;

        dma.dummy = Td {
            flags: TD_CC_NOT_ACCESSED << TD_CC_SHIFT,
            cbp: 0,
            next_td: 0,
            be: 0,
        };
        dma.status_td = Td {
            flags: (TD_CC_NOT_ACCESSED << TD_CC_SHIFT)
                | if in_dir { TD_DP_OUT } else { TD_DP_IN }
                | TD_T_DATA1
                | TD_DI_NONE,
            cbp: 0,
            next_td: dummy_phys,
            be: 0,
        };
        dma.data_td = Td {
            flags: (TD_CC_NOT_ACCESSED << TD_CC_SHIFT)
                | if in_dir { TD_DP_IN } else { TD_DP_OUT }
                | TD_T_DATA1
                | TD_DI_NONE
                | TD_R,
            cbp: if data.is_empty() { 0 } else { data_phys },
            next_td: status_td_phys,
            be: if data.is_empty() {
                0
            } else {
                data_phys + data.len() as u32 - 1
            },
        };
        dma.setup_td = Td {
            flags: (TD_CC_NOT_ACCESSED << TD_CC_SHIFT) | TD_DP_SETUP | TD_T_DATA0 | TD_DI_NONE,
            cbp: setup_phys,
            next_td: if data.is_empty() {
                status_td_phys
            } else {
                data_td_phys
            },
            be: setup_phys + 7,
        };
        dma.ed = Ed {
            flags: ed_flags(addr, 0, mps.max(8), ls),
            tail_td: dummy_phys,
            head_td: setup_td_phys,
            next_ed: 0,
        };

        // Make descriptor writes globally visible before the controller can DMA.
        core::sync::atomic::fence(Ordering::SeqCst);

        // Stop non-periodic schedules while replacing ControlHeadED. Linux
        // starts with CBSR=3 and enables CLE/BLE on demand; mirror that model
        // instead of leaving an empty bulk schedule enabled on ALi M5237.
        let ctrl = self.r32(HC_CONTROL);
        self.w32(HC_CONTROL, ctrl & !(CTRL_CLE | CTRL_BLE));
        let _ = self.r32(HC_CONTROL); // flush posted PCI write
        self.w32(HC_CONTROLHEADED, ed_phys);
        self.w32(HC_CONTROLCURRENTED, 0);
        core::sync::atomic::fence(Ordering::SeqCst);
        self.w32(
            HC_CONTROL,
            (ctrl & !(CTRL_HCFS_MASK | CTRL_CLE | CTRL_BLE | CTRL_CBSR))
                | CTRL_HCFS_OPERATIONAL
                | CTRL_CBSR
                | CTRL_CLE,
        );
        let _ = self.r32(HC_CONTROL); // flush posted writes
        self.w32(HC_CMDSTATUS, CMD_CLF);
        let _ = self.r32(HC_CMDSTATUS); // force posted write onto PCI

        let mut ok = false;
        let wait_start = self.frame_number();
        let mut wait_last_frame = wait_start;
        let mut wait_stagnant_polls = 0u32;
        while self.frames_since(wait_start) < 500 {
            let setup_cc = dma.setup_td.cc();
            let status_cc = dma.status_td.cc();
            if setup_cc != TD_CC_NOT_ACCESSED && status_cc != TD_CC_NOT_ACCESSED {
                ok = true;
                break;
            }
            if !self.frame_clock_alive(&mut wait_last_frame, &mut wait_stagnant_polls) {
                break;
            }
            core::hint::spin_loop();
        }

        // Stop HC access to the descriptor before reusing this DMA page. Also
        // switch CLE off: after a failed transfer in particular, leaving an
        // empty control schedule enabled with CLF latched can poison the next
        // hotplug enumeration on old M5237 hardware.
        dma.ed.flags |= ED_SKIP;
        core::sync::atomic::fence(Ordering::SeqCst);
        let ctrl_after = self.r32(HC_CONTROL);
        self.w32(HC_CONTROL, ctrl_after & !CTRL_CLE);
        let _ = self.r32(HC_CONTROL);
        self.w32(HC_CONTROLHEADED, 0);
        self.w32(HC_CONTROLCURRENTED, 0);
        let _ = self.r32(HC_CONTROLHEADED);

        if !ok {
            println!(
                "[ohci] ctrl timeout mmio={:#x} ctrl={:08x} cmd={:08x} int={:08x} done={:08x} head={:08x} cur={:08x} frame={} hcca_frame={} rem={:08x} periodic={:08x} setup_cc={} data_cc={} stat_cc={}",
                self.mmio,
                self.r32(HC_CONTROL),
                self.r32(HC_CMDSTATUS),
                self.r32(HC_INTSTATUS),
                self.r32(HC_DONEHEAD),
                self.r32(HC_CONTROLHEADED),
                self.r32(HC_CONTROLCURRENTED),
                self.r32(HC_FMNUMBER) & 0xffff,
                unsafe { read_volatile(&(*self.hcca).frame_number) as u32 },
                self.r32(HC_FMREMAINING),
                self.r32(HC_PERIODICSTART),
                dma.setup_td.cc(),
                dma.data_td.cc(),
                dma.status_td.cc(),
            );
            return Err("OHCI: control timeout");
        }
        if dma.setup_td.cc() != 0 {
            println!("[ohci] SETUP cc={}", dma.setup_td.cc());
            return Err("OHCI: SETUP failed");
        }
        if !data.is_empty() {
            let data_cc = dma.data_td.cc();
            if data_cc != 0 && data_cc != 9 {
                println!("[ohci] DATA cc={}", data_cc);
                return Err("OHCI: DATA failed");
            }
        }
        if dma.status_td.cc() != 0 && dma.status_td.cc() != 9 {
            println!("[ohci] STATUS cc={}", dma.status_td.cc());
            return Err("OHCI: STATUS failed");
        }

        if in_dir && !data.is_empty() {
            data.copy_from_slice(&dma.data[..data.len()]);
        }
        Ok(data.len())
    }

    /// Bulk IN or OUT on `ep` (endpoint number, no direction bit).
    ///
    /// This follows the Linux OHCI queue model: one persistent ED per endpoint,
    /// a permanent dummy tail TD, and real TDs appended before that dummy. Bulk
    /// TDs use TD_T_TOGGLE so the controller carries DATA0/DATA1 in ED.HeadP.C.
    pub fn bulk(
        &self,
        addr: u8,
        ep: u8,
        mps: u16,
        data: &mut [u8],
        in_dir: bool,
    ) -> Result<usize, &'static str> {
        if data.is_empty() {
            return Ok(0);
        }
        let n = data.len();
        let data_dma = dma_alloc_for("ohci bulk data", n, 16, u32::MAX as u64)
            .map_err(|_| "OHCI: bulk DMA allocation failed")?;
        if !in_dir {
            unsafe {
                core::ptr::copy_nonoverlapping(data.as_ptr(), data_dma.as_mut_ptr(), n);
            }
        }
        let data_phys = data_dma.phys.0;
        let last = data_phys
            .checked_add((n as u32).saturating_sub(1))
            .ok_or("OHCI: bulk DMA range overflow")?;

        let (ed, ed_phys, td) = {
            let mut eps = BULK_EPS.lock();
            let pos = eps
                .iter()
                .position(|e| e.mmio == self.mmio && e.addr == addr && e.ep == ep);
            let idx = match pos {
                Some(i) => i,
                None => {
                    let dma = dma_alloc_for(
                        "ohci bulk ED/TD",
                        core::mem::size_of::<BulkDma>(),
                        core::mem::align_of::<BulkDma>(),
                        u32::MAX as u64,
                    )
                    .map_err(|_| "OHCI: bulk descriptor DMA allocation failed")?;
                    let block = dma.as_mut_ptr() as *mut BulkDma;
                    unsafe {
                        core::ptr::write(
                            block,
                            BulkDma {
                                ed: empty_ed(),
                                td: [empty_td(), empty_td()],
                            },
                        );
                    }
                    let ed = unsafe { &mut (*block).ed as *mut Ed };
                    let td0 = unsafe { &mut (*block).td[0] as *mut Td };
                    let td1 = unsafe { &mut (*block).td[1] as *mut Td };
                    let ed_phys = dma
                        .phys_of(ed.cast::<u8>(), core::mem::size_of::<Ed>())
                        .map_err(|_| "OHCI: bulk ED outside DMA allocation")?
                        .0;
                    let td0_phys = dma
                        .phys_of(td0.cast::<u8>(), core::mem::size_of::<Td>())
                        .map_err(|_| "OHCI: bulk TD0 outside DMA allocation")?
                        .0;
                    let td1_phys = dma
                        .phys_of(td1.cast::<u8>(), core::mem::size_of::<Td>())
                        .map_err(|_| "OHCI: bulk TD1 outside DMA allocation")?
                        .0;
                    unsafe {
                        (*ed).flags = (addr as u32) | ((ep as u32) << 7) | ((mps as u32) << 16);
                        (*ed).tail_td = td0_phys;
                        (*ed).head_td = td0_phys;
                        (*ed).next_ed = 0;
                        (*td0).flags = TD_CC_NOT_ACCESSED << TD_CC_SHIFT;
                        (*td1).flags = TD_CC_NOT_ACCESSED << TD_CC_SHIFT;
                    }
                    if let Some(prev) = eps.iter().rev().find(|e| e.mmio == self.mmio) {
                        unsafe {
                            (*prev.ed).next_ed = ed_phys;
                        }
                    }
                    eps.push(BulkEp {
                        mmio: self.mmio,
                        addr,
                        ep,
                        dma,
                        ed,
                        ed_phys,
                        dummy: td0,
                        dummy_phys: td0_phys,
                        spare: td1,
                        spare_phys: td1_phys,
                    });
                    eps.len() - 1
                }
            };

            let state = &mut eps[idx];
            let td = state.dummy;
            let new_dummy = state.spare;
            let new_dummy_phys = state.spare_phys;
            unsafe {
                *new_dummy = Td {
                    flags: TD_CC_NOT_ACCESSED << TD_CC_SHIFT,
                    cbp: 0,
                    next_td: 0,
                    be: 0,
                };
                (*td).flags = (TD_CC_NOT_ACCESSED << TD_CC_SHIFT)
                    | if in_dir { TD_DP_IN } else { TD_DP_OUT }
                    | TD_DI_NONE
                    | TD_R;
                (*td).cbp = data_phys;
                (*td).next_td = new_dummy_phys;
                (*td).be = last;
                (*state.ed).tail_td = new_dummy_phys;
            }
            core::mem::swap(&mut state.dummy, &mut state.spare);
            core::mem::swap(&mut state.dummy_phys, &mut state.spare_phys);
            (state.ed, state.ed_phys, td)
        };

        let head = self.r32(HC_BULKHEADED) & !0xF;
        if head == 0 {
            self.w32(HC_BULKHEADED, ed_phys);
            self.w32(HC_BULKCURRENTED, 0);
        }
        let ctrl = self.r32(HC_CONTROL);
        self.w32(
            HC_CONTROL,
            (ctrl & !CTRL_HCFS_MASK) | CTRL_HCFS_OPERATIONAL | CTRL_CLE | CTRL_BLE,
        );
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        self.w32(HC_CMDSTATUS, CMD_BLF);

        let mut ok = false;
        let wait_start = self.frame_number();
        let mut wait_last_frame = wait_start;
        let mut wait_stagnant_polls = 0u32;
        while self.frames_since(wait_start) < 2000 {
            if unsafe { read_volatile(&(*td).flags) } >> TD_CC_SHIFT != TD_CC_NOT_ACCESSED {
                ok = true;
                break;
            }
            if !self.frame_clock_alive(&mut wait_last_frame, &mut wait_stagnant_polls) {
                break;
            }
            core::hint::spin_loop();
        }

        if !ok {
            println!(
                "[ohci] bulk TIMEOUT cc={} ctrl={:08x} cmd={:08x} int={:08x} done={:08x} head=0x{:08x} current=0x{:08x} ed_head=0x{:08x} ed_tail=0x{:08x}",
                unsafe { read_volatile(&(*td).flags) } >> TD_CC_SHIFT,
                self.r32(HC_CONTROL),
                self.r32(HC_CMDSTATUS),
                self.r32(HC_INTSTATUS),
                self.r32(HC_DONEHEAD),
                self.r32(HC_BULKHEADED),
                self.r32(HC_BULKCURRENTED),
                unsafe { read_volatile(&(*ed).head_td) },
                unsafe { read_volatile(&(*ed).tail_td) }
            );
            let _ = dma_free(data_dma);
            return Err("OHCI: bulk timeout");
        }

        let cc = unsafe { read_volatile(&(*td).flags) } >> TD_CC_SHIFT;
        if cc != 0 && cc != 9 {
            println!("[ohci] bulk cc={}", cc);
            let _ = dma_free(data_dma);
            return Err("OHCI: bulk failed");
        }

        if in_dir {
            unsafe {
                core::ptr::copy_nonoverlapping(data_dma.as_mut_ptr(), data.as_mut_ptr(), n);
            }
        }
        let _ = dma_free(data_dma);
        Ok(n)
    }

    /// Interrupt IN/OUT on the periodic list (HID boot reports).
    pub fn interrupt(
        &self,
        addr: u8,
        ep: u8,
        mps: u16,
        data: &mut [u8],
        in_dir: bool,
        ls: bool,
    ) -> Result<usize, &'static str> {
        if data.is_empty() {
            return Ok(0);
        }
        let n = data.len();
        let desc_dma = dma_alloc_for(
            "ohci intr ED/TD",
            core::mem::size_of::<InterruptDma>(),
            core::mem::align_of::<InterruptDma>(),
            u32::MAX as u64,
        )
        .map_err(|_| "OHCI: interrupt descriptor DMA allocation failed")?;
        let data_dma = match dma_alloc_for("ohci intr data", n, 16, u32::MAX as u64) {
            Ok(v) => v,
            Err(_) => {
                let _ = dma_free(desc_dma);
                return Err("OHCI: interrupt data DMA allocation failed");
            }
        };
        if !in_dir {
            unsafe {
                core::ptr::copy_nonoverlapping(data.as_ptr(), data_dma.as_mut_ptr(), n);
            }
        }

        let block = desc_dma.as_mut_ptr() as *mut InterruptDma;
        let ed = unsafe { &mut (*block).ed as *mut Ed };
        let td = unsafe { &mut (*block).td as *mut Td };
        let dummy = unsafe { &mut (*block).dummy as *mut Td };
        let ed_phys = desc_dma
            .phys_of(ed.cast::<u8>(), core::mem::size_of::<Ed>())
            .map_err(|_| "OHCI: interrupt ED outside DMA allocation")?
            .0;
        let td_phys = desc_dma
            .phys_of(td.cast::<u8>(), core::mem::size_of::<Td>())
            .map_err(|_| "OHCI: interrupt TD outside DMA allocation")?
            .0;
        let dummy_phys = desc_dma
            .phys_of(dummy.cast::<u8>(), core::mem::size_of::<Td>())
            .map_err(|_| "OHCI: interrupt dummy TD outside DMA allocation")?
            .0;
        let data_phys = data_dma.phys.0;
        let last = data_phys
            .checked_add((n as u32).saturating_sub(1))
            .ok_or("OHCI: interrupt DMA range overflow")?;
        let data1 = toggle_of(addr, ep);
        let saved_periodic = unsafe { (*self.hcca).int_table };
        unsafe {
            *dummy = Td {
                flags: TD_CC_NOT_ACCESSED << TD_CC_SHIFT,
                cbp: 0,
                next_td: 0,
                be: 0,
            };
            *td = Td {
                flags: (TD_CC_NOT_ACCESSED << TD_CC_SHIFT)
                    | if in_dir { TD_DP_IN } else { TD_DP_OUT }
                    | td_toggle(data1)
                    | TD_DI_NONE
                    | TD_R,
                cbp: data_phys,
                next_td: dummy_phys,
                be: last,
            };
            *ed = Ed {
                flags: ed_flags(addr, ep, mps.max(1), ls),
                tail_td: dummy_phys,
                head_td: td_phys,
                next_ed: saved_periodic[0],
            };
            let hcca = &mut *self.hcca;
            for slot in hcca.int_table.iter_mut() {
                *slot = ed_phys;
            }
        }
        let ctrl = self.r32(HC_CONTROL);
        self.w32(HC_CONTROL, ctrl | CTRL_PLE | CTRL_HCFS_OPERATIONAL);

        let mut ok = false;
        let wait_start = self.frame_number();
        let mut wait_last_frame = wait_start;
        let mut wait_stagnant_polls = 0u32;
        while self.frames_since(wait_start) < 200 {
            if unsafe { (*td).cc() } != TD_CC_NOT_ACCESSED {
                ok = true;
                break;
            }
            if !self.frame_clock_alive(&mut wait_last_frame, &mut wait_stagnant_polls) {
                break;
            }
            core::hint::spin_loop();
        }
        unsafe {
            (*ed).flags |= ED_SKIP;
            (*self.hcca).int_table = saved_periodic;
        }
        if !ok {
            let _ = dma_free(data_dma);
            let _ = dma_free(desc_dma);
            return Err("OHCI: interrupt timeout");
        }
        let cc = unsafe { (*td).cc() };
        if cc != 0 && cc != 9 {
            let _ = dma_free(data_dma);
            let _ = dma_free(desc_dma);
            return Err("OHCI: interrupt failed");
        }
        set_toggle(addr, ep, unsafe { ((*ed).head_td & 2) != 0 });
        if in_dir {
            unsafe {
                core::ptr::copy_nonoverlapping(data_dma.as_mut_ptr(), data.as_mut_ptr(), n);
            }
        }
        let _ = dma_free(data_dma);
        let _ = dma_free(desc_dma);
        Ok(n)
    }

    /// Drop host-controller endpoint state belonging to a physically removed
    /// USB address. Device/class/VFS state is removed by usb::device first;
    /// this removes the stale OHCI bulk EDs that otherwise remain linked in
    /// HcBulkHeadED across a disconnect/reconnect cycle.
    pub(crate) fn disconnect_address(&self, addr: u8) {
        let ctrl = self.r32(HC_CONTROL);
        self.w32(HC_CONTROL, ctrl & !(CTRL_CLE | CTRL_BLE));
        let _ = self.r32(HC_CONTROL); // flush before editing the ED chain
        self.w32(HC_CONTROLHEADED, 0);
        self.w32(HC_CONTROLCURRENTED, 0);

        let (first_phys, removed) = {
            let mut eps = BULK_EPS.lock();
            let mut removed = Vec::new();
            let mut i = 0usize;
            while i < eps.len() {
                if eps[i].mmio == self.mmio && eps[i].addr == addr {
                    removed.push(eps.remove(i));
                } else {
                    i += 1;
                }
            }

            let indices: Vec<usize> = eps
                .iter()
                .enumerate()
                .filter_map(|(i, e)| if e.mmio == self.mmio { Some(i) } else { None })
                .collect();

            for (n, &idx) in indices.iter().enumerate() {
                let next = indices
                    .get(n + 1)
                    .map(|&next_idx| eps[next_idx].ed_phys)
                    .unwrap_or(0);
                unsafe {
                    (*eps[idx].ed).next_ed = next;
                }
            }

            (
                indices.first().map(|&i| eps[i].ed_phys).unwrap_or(0),
                removed,
            )
        };
        for ep in removed {
            let _ = dma_free(ep.dma);
        }

        self.w32(HC_BULKHEADED, first_phys);
        self.w32(HC_BULKCURRENTED, 0);
        core::sync::atomic::fence(Ordering::SeqCst);

        // Restore the bulk schedule only if this controller still owns at
        // least one bulk endpoint. Otherwise leave BLE off with an empty head.
        if first_phys != 0 {
            self.w32(HC_CONTROL, ctrl & !CTRL_CLE);
        } else {
            self.w32(HC_CONTROL, ctrl & !(CTRL_CLE | CTRL_BLE));
        }
        let _ = self.r32(HC_CONTROL);

        TOGGLE.lock()[addr as usize & 0x7f] = 0;
        EP0_MPS.lock()[addr as usize & 0x7f] = 8;
        EP0_LS.lock()[addr as usize & 0x7f] = 0;
    }

    /// Reset every connected port and bind a class driver.
    pub fn enumerate_ports(&self) {
        for p in 0..self.nports {
            self.enumerate_port(p);
        }
    }

    /// Enumerate one root-hub port. This is intentionally outside IRQ context.
    pub fn enumerate_port(&self, port: u8) {
        match self.reset_port(port) {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                println!("[ohci] port {} reset: {}", port + 1, e);
                return;
            }
        }
        let port_status = self.port_status(port);
        let ls = port_status & PS_LSDA != 0;
        match self.address_and_bind_on_port(port, ls) {
            Ok(addr) => {
                ENUM_FAIL_MASK.fetch_and(!self.enum_fail_bit(port), Ordering::Relaxed);
                println!(
                    "[ohci] port {} addr={}{}",
                    port + 1,
                    addr,
                    if ls { " LS" } else { " FS" }
                );
            }
            Err(e) => {
                ENUM_FAIL_MASK.fetch_or(self.enum_fail_bit(port), Ordering::Relaxed);
                println!(
                    "[ohci] port {}: {} (retry latched until disconnect)",
                    port + 1,
                    e
                );
            }
        }
    }

    /// Clear all root-hub change latches and the top-level RHSC bit.
    /// Keep this separate from enumeration so init can drain stale BIOS/reset
    /// events before the PIC line is ever unmasked.
    fn ack_root_hub_changes(&self) {
        for p in 0..self.nports {
            let status = self.port_status(p);
            let changes = status & 0xFFFF_0000;
            if changes != 0 {
                self.write_port(p, changes);
            }
        }
        self.w32(HC_INTSTATUS, INTR_RHSC);
        let _ = self.r32(HC_INTSTATUS); // flush posted write
    }

    /// Scan root-hub connection state after an RHSC interrupt.
    pub fn poll_root_hub(&self) {
        for p in 0..self.nports {
            // Do not infer power state from PPS here. Old ALi root hubs can
            // report surprising PPS values while disconnected, and repeatedly
            // writing SetPortPower on every poll prevents normal edge handling.
            // Initial root-hub power is established once in start().
            let status = self.port_status(p);
            let connected = status & PS_CCS != 0;
            let known = crate::drivers::usb::device::find(self.mmio, p).is_some();

            let fail_bit = self.enum_fail_bit(p);
            let failed = ENUM_FAIL_MASK.load(Ordering::Relaxed) & fail_bit != 0;

            if connected && !known && !failed {
                println!(
                    "[ohci] hotplug: mmio={:#x} port {} connected status={:08x}",
                    self.mmio,
                    p + 1,
                    status,
                );
                // Debounce against the controller's own 1 kHz USB frame clock,
                // not an uncalibrated CPU spin. Leave IRQs enabled while the
                // connector settles; only reset/enumeration is atomic against
                // the PIT scheduler on this old M5237.
                let debounce_start = self.frame_number();
                let mut debounce_last_frame = debounce_start;
                let mut debounce_stagnant_polls = 0u32;
                while self.frames_since(debounce_start) < 100 {
                    if self.port_status(p) & PS_CCS == 0 {
                        break;
                    }
                    if !self
                        .frame_clock_alive(&mut debounce_last_frame, &mut debounce_stagnant_polls)
                    {
                        break;
                    }
                    core::hint::spin_loop();
                }
                if self.port_status(p) & PS_CCS != 0 {
                    interrupt_sync::without_interrupts(|| self.enumerate_port(p));
                }
            } else if !connected {
                // Physical disconnect arms a fresh enumeration attempt. A
                // failed enumeration never enters DEVICES, so log that case too
                // instead of making subsequent unplug look like "no event".
                ENUM_FAIL_MASK.fetch_and(!fail_bit, Ordering::Relaxed);
                if known {
                    println!("[ohci] hotplug: port {} disconnected", p + 1);
                    crate::drivers::usb::device::disconnect_port(self, p);
                } else if failed {
                    println!("[ohci] hotplug: port {} disconnected; retry rearmed", p + 1);
                }
            }

            // Port change bits are W1C and are the real source behind RHSC on
            // controllers that implement RHSC as a level interrupt.
            let changes = status & 0xFFFF_0000;
            if changes != 0 {
                self.write_port(p, changes);
            }
        }

        // Keep the top-level RHSC latch drained.  Hardware RHSC interrupts are
        // deliberately disabled for now: legacy IRQ9 is shared on the target
        // C1M platform and the kernel does not yet have a shared IRQ dispatcher.
        self.w32(HC_INTSTATUS, INTR_RHSC);
        let _ = self.r32(HC_INTSTATUS); // flush posted write
    }

    /// Default-state device on the wire → SET_ADDRESS → class bind.
    pub fn address_and_bind(&self, ls: bool) -> Result<u8, &'static str> {
        self.address_and_bind_on_port(0xFF, ls)
    }

    fn address_and_bind_on_port(&self, port: u8, ls: bool) -> Result<u8, &'static str> {
        let mps8 = 8;
        let mut hdr = [0u8; 8];
        self.control_ex(
            0,
            &[0x80, 6, 0x00, 0x01, 0, 0, 8, 0],
            &mut hdr,
            true,
            mps8,
            ls,
        )?;
        let mps = if hdr[7] == 8 || hdr[7] == 16 || hdr[7] == 32 || hdr[7] == 64 {
            hdr[7] as u16
        } else {
            8
        };
        let mut desc = [0u8; 18];
        self.control_ex(
            0,
            &[0x80, 6, 0x00, 0x01, 0, 0, 18, 0],
            &mut desc,
            true,
            mps,
            ls,
        )?;
        let vid = u16::from_le_bytes([desc[8], desc[9]]);
        let pid = u16::from_le_bytes([desc[10], desc[11]]);
        println!("[ohci] device {:04x}:{:04x} mps0={}", vid, pid, mps);

        let addr = alloc_addr();
        set_ep0(0, mps, ls);
        set_ep0(addr, mps, ls);
        let mut empty: [u8; 0] = [];
        self.control_ex(
            0,
            &[0x00, 5, addr, 0, 0, 0, 0, 0],
            &mut empty,
            false,
            mps,
            ls,
        )?;
        self.wait_frames(2)?;
        crate::drivers::usb::device::bind_with_port(self, port, addr, &desc);
        Ok(addr)
    }
}

pub fn poll_hotplug() {
    // Keep polling cheap on the Crusoe but responsive at the current 200 Hz PIT.
    // Unlike the old /100 divider, /10 does not turn hotplug into multi-second
    // latency once other runnable tasks reduce the amount of idle CPU time.
    if ROOT_HUB_POLL_DIV.fetch_add(1, Ordering::Relaxed) % 10 != 0 {
        return;
    }
    let controllers = CONTROLLERS.lock();
    for hc in controllers.iter() {
        hc.poll_root_hub();
    }
}

pub fn init_all() {
    let devices = pci::enumerate();
    let mut n = 0u32;
    for dev in devices.iter() {
        if dev.class_code != class::SERIAL_BUS
            || dev.subclass != subclass::USB
            || dev.prog_if != PROG_IF_OHCI
        {
            continue;
        }
        // Do not skip an M5237 merely because firmware left Memory/BusMaster
        // decode disabled.  On the PCG-C1MHP (same C1MW platform as C1MAH),
        // 00:0f.0 starts as command 0x0010 and Linux deliberately enables it;
        // that controller owns the built-in Sony Memory Stick reader.  Probe()
        // enables only PCI Memory + BusMaster before touching OHCI registers.
        match Ohci::probe(dev) {
            Ok(mut hc) => {
                if let Err(e) = hc.start() {
                    println!("[ohci] start failed: {}", e);
                    continue;
                }
                let mmio = hc.mmio;

                // The HC interrupt block is still fully disabled here. Initial
                // port resets/enumeration themselves generate RHSC changes, so
                // doing this before enabling RHSC avoids a pending IRQ at STI.
                CONTROLLERS.lock().push(hc);
                let controller = {
                    let controllers = CONTROLLERS.lock();
                    controllers.iter().find(|hc| hc.mmio == mmio).copied()
                };
                if let Some(hc) = controller {
                    hc.enumerate_ports();
                    hc.ack_root_hub_changes();
                    hc.w32(HC_INTDIS, 0xFFFF_FFFF);
                    hc.w32(HC_INTSTATUS, 0xFFFF_FFFF);
                }
                n += 1;
            }
            Err(e) => println!(
                "[ohci] probe {:02x}:{:02x}.{}: {}",
                dev.bus, dev.device, dev.function, e
            ),
        }
    }
    if n == 0 {
        println!("[ohci] no OHCI controller (class 0C:03:10)");
    } else {
        println!("[ohci] {} controller(s) ready", n);
    }
}
