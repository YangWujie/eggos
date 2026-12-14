//! Driver for qemu's virtio MMIO disk device.

use core::arch::asm;
use core::cell::UnsafeCell;
use core::ffi::{c_int, c_void};
use core::ptr::{self, read_volatile, write_volatile};

use crate::dev::printk::panic;
use crate::fs::bio::Buf;
use crate::mm::kalloc::kalloc;
use crate::proc::process::{sleep, sleep_prepare, wakeup};
use crate::string::fill_raw;
use crate::sync::spinlock::SpinLock;

const VIRTIO0: usize = 0x1000_1000;
const NUM: usize = 8;
const BSIZE: usize = 1024;

const VIRTIO_MMIO_MAGIC_VALUE: usize = 0x000;
const VIRTIO_MMIO_VERSION: usize = 0x004;
const VIRTIO_MMIO_DEVICE_ID: usize = 0x008;
const VIRTIO_MMIO_VENDOR_ID: usize = 0x00c;
const VIRTIO_MMIO_DEVICE_FEATURES: usize = 0x010;
const VIRTIO_MMIO_DRIVER_FEATURES: usize = 0x020;
const VIRTIO_MMIO_QUEUE_SEL: usize = 0x030;
const VIRTIO_MMIO_QUEUE_NUM_MAX: usize = 0x034;
const VIRTIO_MMIO_QUEUE_NUM: usize = 0x038;
const VIRTIO_MMIO_QUEUE_READY: usize = 0x044;
const VIRTIO_MMIO_QUEUE_NOTIFY: usize = 0x050;
const VIRTIO_MMIO_INTERRUPT_STATUS: usize = 0x060;
const VIRTIO_MMIO_INTERRUPT_ACK: usize = 0x064;
const VIRTIO_MMIO_STATUS: usize = 0x070;
const VIRTIO_MMIO_QUEUE_DESC_LOW: usize = 0x080;
const VIRTIO_MMIO_QUEUE_DESC_HIGH: usize = 0x084;
const VIRTIO_MMIO_DRIVER_DESC_LOW: usize = 0x090;
const VIRTIO_MMIO_DRIVER_DESC_HIGH: usize = 0x094;
const VIRTIO_MMIO_DEVICE_DESC_LOW: usize = 0x0a0;
const VIRTIO_MMIO_DEVICE_DESC_HIGH: usize = 0x0a4;

const VIRTIO_CONFIG_S_ACKNOWLEDGE: u32 = 1;
const VIRTIO_CONFIG_S_DRIVER: u32 = 2;
const VIRTIO_CONFIG_S_DRIVER_OK: u32 = 4;
const VIRTIO_CONFIG_S_FEATURES_OK: u32 = 8;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;

const VRING_DESC_F_NEXT: u16 = 1;
const VRING_DESC_F_WRITE: u16 = 2;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtqDesc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

#[repr(C)]
struct VirtqAvail {
    flags: u16,
    idx: u16,
    ring: [u16; NUM],
    unused: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtqUsedElem {
    id: u32,
    len: u32,
}

#[repr(C)]
struct VirtqUsed {
    flags: u16,
    idx: u16,
    ring: [VirtqUsedElem; NUM],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtioBlkReq {
    kind: u32,
    reserved: u32,
    sector: u64,
}

/// DMA-shared per-slot request header and device-written status byte.
///
/// Kept outside `SpinLock<DiskState>` inside `UnsafeCell` so holding `&mut
/// DiskState` while another descriptor is in flight never aliases hardware DMA.
struct DmaSlots {
    ops: [UnsafeCell<VirtioBlkReq>; NUM],
    status: [UnsafeCell<u8>; NUM],
}

// SAFETY: slot ownership is serialized by `DISK` (a slot is written by the
// driver only before notifying the device and read after completion), and
// DMA-shared fields are accessed with volatile operations.
unsafe impl Sync for DmaSlots {}

static DMA_SLOTS: DmaSlots = DmaSlots {
    ops: [const {
        UnsafeCell::new(VirtioBlkReq {
            kind: 0,
            reserved: 0,
            sector: 0,
        })
    }; NUM],
    status: [const { UnsafeCell::new(0) }; NUM],
};

struct DiskState {
    desc: *mut VirtqDesc,
    avail: *mut VirtqAvail,
    used: *mut VirtqUsed,
    free: [bool; NUM],
    used_idx: u16,
    inflight: [*mut Buf; NUM],
}

// SAFETY: `DiskState` is only accessed while holding `DISK`; the virtqueue
// pages and `Buf` pointers are physical kernel addresses valid across harts.
unsafe impl Send for DiskState {}

impl DiskState {
    const fn new() -> Self {
        Self {
            desc: ptr::null_mut(),
            avail: ptr::null_mut(),
            used: ptr::null_mut(),
            free: [false; NUM],
            used_idx: 0,
            inflight: [ptr::null_mut(); NUM],
        }
    }

    fn alloc_desc(&mut self) -> Option<usize> {
        let mut i = 0usize;
        while i < NUM {
            if unsafe { *self.free.get_unchecked(i) } {
                unsafe { *self.free.get_unchecked_mut(i) = false };
                return Some(i);
            }
            i += 1;
        }
        None
    }

    unsafe fn free_desc(&mut self, i: usize) {
        if i >= NUM {
            unsafe { panic(c"free_desc 1".as_ptr()) };
        }
        if unsafe { *self.free.get_unchecked(i) } {
            unsafe { panic(c"free_desc 2".as_ptr()) };
        }

        let desc = unsafe { self.desc.add(i) };
        unsafe {
            write_volatile(
                desc,
                VirtqDesc {
                    addr: 0,
                    len: 0,
                    flags: 0,
                    next: 0,
                },
            );
            *self.free.get_unchecked_mut(i) = true;
            wakeup(free_chan());
        }
    }

    unsafe fn free_chain(&mut self, mut i: usize) {
        loop {
            let desc = unsafe { read_volatile(self.desc.add(i)) };
            unsafe { self.free_desc(i) };
            if desc.flags & VRING_DESC_F_NEXT != 0 {
                i = desc.next as usize;
            } else {
                break;
            }
        }
    }

    unsafe fn alloc3_desc(&mut self) -> Option<[usize; 3]> {
        let mut idx = [0usize; 3];
        let mut i = 0usize;
        while i < 3 {
            match self.alloc_desc() {
                Some(id) => unsafe { *idx.get_unchecked_mut(i) = id },
                None => {
                    let mut j = 0usize;
                    while j < i {
                        unsafe { self.free_desc(*idx.get_unchecked(j)) };
                        j += 1;
                    }
                    return None;
                }
            }
            i += 1;
        }
        Some(idx)
    }
}

static DISK: SpinLock<DiskState> = SpinLock::new_with(b"virtio_disk\0", DiskState::new());
static FREE_CHAN: u8 = 0;

#[inline]
fn free_chan() -> *mut c_void {
    ptr::addr_of!(FREE_CHAN) as *mut c_void
}

#[inline]
unsafe fn read_reg(reg: usize) -> u32 {
    unsafe { read_volatile((VIRTIO0 + reg) as *const u32) }
}

#[inline]
unsafe fn write_reg(reg: usize, value: u32) {
    unsafe { write_volatile((VIRTIO0 + reg) as *mut u32, value) };
}

#[inline]
unsafe fn io_fence() {
    unsafe { asm!("fence iorw, iorw", options(nostack)) };
}

#[no_mangle]
pub(crate) unsafe extern "C" fn virtio_disk_init() {
    let mut disk = DISK.lock();
    let mut status = 0u32;

    if unsafe { read_reg(VIRTIO_MMIO_MAGIC_VALUE) } != 0x7472_6976
        || unsafe { read_reg(VIRTIO_MMIO_VERSION) } != 2
        || unsafe { read_reg(VIRTIO_MMIO_DEVICE_ID) } != 2
        || unsafe { read_reg(VIRTIO_MMIO_VENDOR_ID) } != 0x554d_4551
    {
        unsafe { panic(c"could not find virtio disk".as_ptr()) };
    }

    unsafe { write_reg(VIRTIO_MMIO_STATUS, status) };

    status |= VIRTIO_CONFIG_S_ACKNOWLEDGE;
    unsafe { write_reg(VIRTIO_MMIO_STATUS, status) };
    status |= VIRTIO_CONFIG_S_DRIVER;
    unsafe { write_reg(VIRTIO_MMIO_STATUS, status) };

    let mut features = unsafe { read_reg(VIRTIO_MMIO_DEVICE_FEATURES) } as u64;
    features &= !(1 << 5);
    features &= !(1 << 7);
    features &= !(1 << 9);
    features &= !(1 << 11);
    features &= !(1 << 12);
    features &= !(1 << 27);
    features &= !(1 << 28);
    features &= !(1 << 29);
    unsafe { write_reg(VIRTIO_MMIO_DRIVER_FEATURES, features as u32) };

    status |= VIRTIO_CONFIG_S_FEATURES_OK;
    unsafe { write_reg(VIRTIO_MMIO_STATUS, status) };

    status = unsafe { read_reg(VIRTIO_MMIO_STATUS) };
    if status & VIRTIO_CONFIG_S_FEATURES_OK == 0 {
        unsafe { panic(c"virtio disk FEATURES_OK unset".as_ptr()) };
    }

    unsafe { write_reg(VIRTIO_MMIO_QUEUE_SEL, 0) };
    if unsafe { read_reg(VIRTIO_MMIO_QUEUE_READY) } != 0 {
        unsafe { panic(c"virtio disk should not be ready".as_ptr()) };
    }

    let max = unsafe { read_reg(VIRTIO_MMIO_QUEUE_NUM_MAX) };
    if max == 0 {
        unsafe { panic(c"virtio disk has no queue 0".as_ptr()) };
    }
    if max < NUM as u32 {
        unsafe { panic(c"virtio disk max queue too short".as_ptr()) };
    }

    let Some(desc) = (unsafe { kalloc() }).map(|p| p.cast::<VirtqDesc>()) else {
        unsafe { panic(c"virtio disk kalloc".as_ptr()) };
    };
    let Some(avail) = (unsafe { kalloc() }).map(|p| p.cast::<VirtqAvail>()) else {
        unsafe { panic(c"virtio disk kalloc".as_ptr()) };
    };
    let Some(used) = (unsafe { kalloc() }).map(|p| p.cast::<VirtqUsed>()) else {
        unsafe { panic(c"virtio disk kalloc".as_ptr()) };
    };
    let desc = desc.as_ptr();
    let avail = avail.as_ptr();
    let used = used.as_ptr();
    unsafe {
        fill_raw(desc.cast::<u8>(), 0, 4096);
        fill_raw(avail.cast::<u8>(), 0, 4096);
        fill_raw(used.cast::<u8>(), 0, 4096);
    }
    disk.desc = desc;
    disk.avail = avail;
    disk.used = used;

    unsafe { write_reg(VIRTIO_MMIO_QUEUE_NUM, NUM as u32) };
    unsafe {
        write_reg(VIRTIO_MMIO_QUEUE_DESC_LOW, desc as u64 as u32);
        write_reg(VIRTIO_MMIO_QUEUE_DESC_HIGH, (desc as u64 >> 32) as u32);
        write_reg(VIRTIO_MMIO_DRIVER_DESC_LOW, avail as u64 as u32);
        write_reg(VIRTIO_MMIO_DRIVER_DESC_HIGH, (avail as u64 >> 32) as u32);
        write_reg(VIRTIO_MMIO_DEVICE_DESC_LOW, used as u64 as u32);
        write_reg(VIRTIO_MMIO_DEVICE_DESC_HIGH, (used as u64 >> 32) as u32);
        write_reg(VIRTIO_MMIO_QUEUE_READY, 1);
    }

    let mut i = 0usize;
    while i < NUM {
        unsafe { *disk.free.get_unchecked_mut(i) = true };
        i += 1;
    }

    status |= VIRTIO_CONFIG_S_DRIVER_OK;
    unsafe { write_reg(VIRTIO_MMIO_STATUS, status) };
}

#[no_mangle]
pub(crate) unsafe extern "C" fn virtio_disk_rw(b: *mut Buf, write: c_int) {
    let sector = unsafe { (*b).blockno as u64 * (BSIZE as u64 / 512) };
    let mut disk = DISK.lock();

    let [i0, i1, i2] = loop {
        if let Some(idx) = unsafe { disk.alloc3_desc() } {
            break idx;
        }
        unsafe { sleep_prepare(free_chan()) };
        drop(disk);
        unsafe { sleep() };
        disk = DISK.lock();
    };

    let req_ptr = unsafe { DMA_SLOTS.ops.get_unchecked(i0) }.get();
    let status_ptr = unsafe { DMA_SLOTS.status.get_unchecked(i0) }.get();

    unsafe {
        write_volatile(
            req_ptr,
            VirtioBlkReq {
                kind: if write != 0 {
                    VIRTIO_BLK_T_OUT
                } else {
                    VIRTIO_BLK_T_IN
                },
                reserved: 0,
                sector,
            },
        );

        write_volatile(
            disk.desc.add(i0),
            VirtqDesc {
                addr: req_ptr as u64,
                len: core::mem::size_of::<VirtioBlkReq>() as u32,
                flags: VRING_DESC_F_NEXT,
                next: i1 as u16,
            },
        );

        write_volatile(
            disk.desc.add(i1),
            VirtqDesc {
                addr: (*b).data_ptr() as u64,
                len: BSIZE as u32,
                flags: if write != 0 { 0 } else { VRING_DESC_F_WRITE } | VRING_DESC_F_NEXT,
                next: i2 as u16,
            },
        );

        write_volatile(status_ptr, 0xff);
        write_volatile(
            disk.desc.add(i2),
            VirtqDesc {
                addr: status_ptr as u64,
                len: 1,
                flags: VRING_DESC_F_WRITE,
                next: 0,
            },
        );

        write_volatile(ptr::addr_of_mut!((*b).disk), 1);
        *disk.inflight.get_unchecked_mut(i0) = b;

        let avail = disk.avail;
        let avail_idx = read_volatile(ptr::addr_of!((*avail).idx));
        let slot = (avail_idx as usize) % NUM;
        write_volatile(
            ptr::addr_of_mut!((*avail).ring).cast::<u16>().add(slot),
            i0 as u16,
        );
        io_fence();
        write_volatile(ptr::addr_of_mut!((*avail).idx), avail_idx.wrapping_add(1));
        io_fence();
        write_reg(VIRTIO_MMIO_QUEUE_NOTIFY, 0);

        loop {
            if read_volatile(ptr::addr_of!((*b).disk)) != 1 {
                break;
            }
            sleep_prepare(b.cast::<c_void>());
            drop(disk);
            sleep();
            disk = DISK.lock();
        }

        *disk.inflight.get_unchecked_mut(i0) = ptr::null_mut();
        disk.free_chain(i0);
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn virtio_disk_intr() {
    let mut disk = DISK.lock();

    unsafe {
        let status = read_reg(VIRTIO_MMIO_INTERRUPT_STATUS);
        write_reg(VIRTIO_MMIO_INTERRUPT_ACK, status & 0x3);
        io_fence();

        let used = disk.used;
        while disk.used_idx != read_volatile(ptr::addr_of!((*used).idx)) {
            io_fence();
            let slot = (disk.used_idx as usize) % NUM;
            let elem = read_volatile(
                ptr::addr_of!((*used).ring)
                    .cast::<VirtqUsedElem>()
                    .add(slot),
            );
            let id = elem.id as usize;
            let status_byte = read_volatile(DMA_SLOTS.status.get_unchecked(id).get());

            if status_byte != 0 {
                panic(c"virtio_disk_intr status".as_ptr());
            }

            let b = *disk.inflight.get_unchecked(id);
            write_volatile(ptr::addr_of_mut!((*b).disk), 0);
            wakeup(b.cast::<c_void>());

            disk.used_idx = disk.used_idx.wrapping_add(1);
        }
    }
}
