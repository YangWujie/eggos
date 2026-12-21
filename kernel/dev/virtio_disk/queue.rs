//! Virtqueue ring pages and descriptor-chain management.
//!
//! Ring element accesses use raw pointers from `PhysPage::as_ptr` instead of
//! page-wide slices, because the device concurrently shares these pages by DMA.
//! Volatile accesses prevent the compiler from eliminating or coalescing those
//! shared accesses, but they do not provide CPU/device memory ordering:
//! `io_fence()` calls are required when publishing available entries to the
//! device and when consuming device-written used entries.

use core::ptr::{read_volatile, write_volatile};

use crate::arch::riscv::{io_fence, PGSIZE as PGSIZE_U64};
use crate::mm::kalloc::PhysPage;

use super::NUM;

const PAGE_SIZE: usize = PGSIZE_U64 as usize;

pub(super) const VRING_DESC_F_NEXT: u16 = 1;
pub(super) const VRING_DESC_F_WRITE: u16 = 2;

/// A descriptor-ring entry; the device reads the three-descriptor request
/// chain written here.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct VirtqDesc {
    pub(super) addr: u64,
    pub(super) len: u32,
    pub(super) flags: u16,
    pub(super) next: u16,
}

/// The driver-written available ring; the device consumes entries after the
/// published `idx` advances.
#[repr(C)]
struct VirtqAvail {
    flags: u16,
    idx: u16,
    ring: [u16; NUM],
    unused: u16,
}

/// A device-written used-ring entry identifying the completed descriptor chain.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct VirtqUsedElem {
    pub(super) id: u32,
    len: u32,
}

/// The device-written used ring; the driver observes entries after `idx`
/// advances past its local `used_idx`.
#[repr(C)]
struct VirtqUsed {
    flags: u16,
    idx: u16,
    ring: [VirtqUsedElem; NUM],
}

const _: () = assert!(core::mem::offset_of!(VirtqAvail, flags) == 0);
const _: () = assert!(core::mem::offset_of!(VirtqAvail, idx) == 2);
const _: () = assert!(core::mem::offset_of!(VirtqAvail, ring) == 4);
const _: () = assert!(core::mem::offset_of!(VirtqUsed, flags) == 0);
const _: () = assert!(core::mem::offset_of!(VirtqUsed, idx) == 2);
const _: () = assert!(core::mem::offset_of!(VirtqUsed, ring) == 4);
const _: () = assert!(core::mem::size_of::<VirtqDesc>() * NUM <= PAGE_SIZE);
const _: () = assert!(core::mem::size_of::<VirtqAvail>() <= PAGE_SIZE);
const _: () = assert!(core::mem::size_of::<VirtqUsed>() <= PAGE_SIZE);

/// Owned descriptor ring page with typed volatile element access.
struct DescRing {
    page: PhysPage,
}

impl DescRing {
    fn allocate() -> Self {
        let mut page = PhysPage::alloc().expect("virtio disk kalloc");
        page.zero();
        Self { page }
    }

    #[inline]
    fn addr(&self) -> u64 {
        self.page.addr()
    }

    fn read(&self, i: usize) -> VirtqDesc {
        assert!(i < NUM, "virtio desc index");
        let offset = i * core::mem::size_of::<VirtqDesc>();
        let ptr = self.page.as_ptr().wrapping_add(offset);
        // SAFETY: `i < NUM` and layout assertions keep the pointer within the
        // owned ring page; volatile access shares the descriptor with the device.
        unsafe { read_volatile(ptr.cast::<VirtqDesc>()) }
    }

    fn write(&mut self, i: usize, desc: VirtqDesc) {
        assert!(i < NUM, "virtio desc index");
        let offset = i * core::mem::size_of::<VirtqDesc>();
        let ptr = self.page.as_ptr().wrapping_add(offset);
        // SAFETY: `i < NUM` and layout assertions keep the pointer within the
        // owned ring page; volatile access shares the descriptor with the device.
        unsafe { write_volatile(ptr.cast::<VirtqDesc>(), desc) };
    }
}

/// Owned available ring page with typed volatile field access.
struct AvailRing {
    page: PhysPage,
}

impl AvailRing {
    fn allocate() -> Self {
        let mut page = PhysPage::alloc().expect("virtio disk kalloc");
        page.zero();
        Self { page }
    }

    #[inline]
    fn addr(&self) -> u64 {
        self.page.addr()
    }

    fn idx(&self) -> u16 {
        let offset = core::mem::offset_of!(VirtqAvail, idx);
        let ptr = self.page.as_ptr().wrapping_add(offset);
        // SAFETY: offset/layout assertions keep this within the owned ring page;
        // the index is shared with the device and read with a volatile load.
        unsafe { read_volatile(ptr.cast::<u16>()) }
    }

    fn set_idx(&mut self, idx: u16) {
        let offset = core::mem::offset_of!(VirtqAvail, idx);
        let ptr = self.page.as_ptr().wrapping_add(offset);
        // SAFETY: offset/layout assertions keep this within the owned ring page;
        // the index is shared with the device and written with a volatile store.
        unsafe { write_volatile(ptr.cast::<u16>(), idx) };
    }

    fn write_head(&mut self, slot: usize, head: u16) {
        assert!(slot < NUM, "virtio avail head");
        let offset = core::mem::offset_of!(VirtqAvail, ring) + slot * core::mem::size_of::<u16>();
        let ptr = self.page.as_ptr().wrapping_add(offset);
        // SAFETY: `slot < NUM` and layout assertions keep this within the owned
        // ring page; the entry is shared with the device via volatile access.
        unsafe { write_volatile(ptr.cast::<u16>(), head) };
    }
}

/// Owned used ring page with typed volatile element access.
struct UsedRing {
    page: PhysPage,
}

impl UsedRing {
    fn allocate() -> Self {
        let mut page = PhysPage::alloc().expect("virtio disk kalloc");
        page.zero();
        Self { page }
    }

    #[inline]
    fn addr(&self) -> u64 {
        self.page.addr()
    }

    fn idx(&self) -> u16 {
        let offset = core::mem::offset_of!(VirtqUsed, idx);
        let ptr = self.page.as_ptr().wrapping_add(offset);
        // SAFETY: offset/layout assertions keep this within the owned ring page;
        // the device-written index is observed with a volatile read.
        unsafe { read_volatile(ptr.cast::<u16>()) }
    }

    fn read_elem(&self, slot: usize) -> VirtqUsedElem {
        assert!(slot < NUM, "virtio used slot");
        let offset =
            core::mem::offset_of!(VirtqUsed, ring) + slot * core::mem::size_of::<VirtqUsedElem>();
        let ptr = self.page.as_ptr().wrapping_add(offset);
        // SAFETY: `slot < NUM` and layout assertions keep this within the owned
        // ring page; the device-written entry is observed with a volatile read.
        unsafe { read_volatile(ptr.cast::<VirtqUsedElem>()) }
    }
}

/// Owned virtqueue pages and descriptor-ring state.
///
/// All methods require exclusive access through the disk lock guard, which is
/// enforced by keeping this type private to the driver and inside `DiskState`.
pub(super) struct Virtqueue {
    desc: DescRing,
    avail: AvailRing,
    used: UsedRing,
    /// Per-descriptor occupancy: `true` while part of an allocated chain.
    desc_allocated: [bool; NUM],
    used_idx: u16,
}

impl Virtqueue {
    pub(super) fn allocate() -> Self {
        Self {
            desc: DescRing::allocate(),
            avail: AvailRing::allocate(),
            used: UsedRing::allocate(),
            desc_allocated: [false; NUM],
            used_idx: 0,
        }
    }

    #[inline]
    pub(super) fn desc_addr(&self) -> u64 {
        self.desc.addr()
    }

    #[inline]
    pub(super) fn avail_addr(&self) -> u64 {
        self.avail.addr()
    }

    #[inline]
    pub(super) fn used_addr(&self) -> u64 {
        self.used.addr()
    }

    fn alloc_desc(&mut self) -> Option<usize> {
        for (i, allocated) in self.desc_allocated.iter_mut().enumerate() {
            if !*allocated {
                *allocated = true;
                return Some(i);
            }
        }
        None
    }

    pub(super) fn write_desc(&mut self, i: usize, desc: VirtqDesc) {
        self.desc.write(i, desc);
    }

    fn read_desc(&self, i: usize) -> VirtqDesc {
        self.desc.read(i)
    }

    fn free_desc(&mut self, i: usize) {
        if i >= NUM {
            panic!("free_desc 1");
        }
        if !self.desc_allocated[i] {
            panic!("free_desc 2");
        }

        self.write_desc(
            i,
            VirtqDesc {
                addr: 0,
                len: 0,
                flags: 0,
                next: 0,
            },
        );
        self.desc_allocated[i] = false;
    }

    pub(super) fn free_chain(&mut self, mut i: usize) {
        loop {
            let desc = self.read_desc(i);
            self.free_desc(i);
            if desc.flags & VRING_DESC_F_NEXT != 0 {
                i = desc.next as usize;
            } else {
                break;
            }
        }
    }

    pub(super) fn alloc3_desc(&mut self) -> Option<[usize; 3]> {
        let mut idx = [0usize; 3];
        let mut i = 0usize;
        while i < 3 {
            match self.alloc_desc() {
                Some(id) => idx[i] = id,
                None => {
                    for &prev in &idx[..i] {
                        self.free_desc(prev);
                    }
                    return None;
                }
            }
            i += 1;
        }
        Some(idx)
    }

    pub(super) fn publish_avail(&mut self, head: u16) {
        assert!((head as usize) < NUM, "virtio avail head");
        let avail_idx = self.avail.idx();
        let slot = (avail_idx as usize) % NUM;
        self.avail.write_head(slot, head);
        // The device may consume the new head as soon as it observes `idx`
        // advance. This fence orders all earlier request setup—descriptor
        // writes, the DMA request header and status reset, any prewritten write
        // payload—plus the avail-ring head store before publishing the updated
        // `idx`.
        // SAFETY: ordering fence between ring entry write and index publish.
        unsafe { io_fence() };
        self.avail.set_idx(avail_idx.wrapping_add(1));
        // Order the published `idx` before the caller's queue-notify MMIO
        // write, so the device cannot see the notification first.
        // SAFETY: ordering fence after publishing the available index.
        unsafe { io_fence() };
    }

    pub(super) fn next_used(&mut self) -> Option<VirtqUsedElem> {
        if self.used_idx == self.used.idx() {
            return None;
        }
        // The device writes the used entry before advancing `used.idx`. Once
        // the index read above observes a completion, fence before reading the
        // entry so the CPU cannot consume a stale element by load reordering.
        // SAFETY: ordering fence before reading device-written used entries.
        unsafe { io_fence() };
        let slot = (self.used_idx as usize) % NUM;
        let elem = self.used.read_elem(slot);
        self.used_idx = self.used_idx.wrapping_add(1);
        Some(elem)
    }
}
