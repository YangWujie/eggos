//! Driver for qemu's virtio MMIO disk device.

use core::arch::asm;
use core::ffi::{c_int, c_void};
use core::ptr;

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
    type_: u32,
    reserved: u32,
    sector: u64,
}

#[derive(Clone, Copy)]
struct Info {
    b: *mut Buf,
    status: u8,
}

impl Info {
    const fn new() -> Self {
        Self {
            b: ptr::null_mut(),
            status: 0,
        }
    }
}

struct Disk {
    desc: *mut VirtqDesc,
    avail: *mut VirtqAvail,
    used: *mut VirtqUsed,
    free: [u8; NUM],
    used_idx: u16,
    info: [Info; NUM],
    ops: [VirtioBlkReq; NUM],
    vdisk_lock: SpinLock,
}

impl Disk {
    const fn new() -> Self {
        Self {
            desc: ptr::null_mut(),
            avail: ptr::null_mut(),
            used: ptr::null_mut(),
            free: [0; NUM],
            used_idx: 0,
            info: [Info::new(); NUM],
            ops: [VirtioBlkReq {
                type_: 0,
                reserved: 0,
                sector: 0,
            }; NUM],
            vdisk_lock: SpinLock::new(b"virtio_disk\0"),
        }
    }
}

static mut DISK: Disk = Disk::new();

#[inline]
fn disk() -> *mut Disk {
    ptr::addr_of_mut!(DISK)
}

#[inline]
unsafe fn read_reg(reg: usize) -> u32 {
    unsafe { ptr::read_volatile((VIRTIO0 + reg) as *const u32) }
}

#[inline]
unsafe fn write_reg(reg: usize, value: u32) {
    unsafe { ptr::write_volatile((VIRTIO0 + reg) as *mut u32, value) };
}

#[inline]
unsafe fn io_fence() {
    unsafe { asm!("fence iorw, iorw", options(nostack)) };
}

unsafe fn alloc_desc() -> c_int {
    let d = disk();
    let mut i = 0usize;
    while i < NUM {
        if unsafe { *(*d).free.get_unchecked(i) } != 0 {
            unsafe { *(*d).free.get_unchecked_mut(i) = 0 };
            return i as c_int;
        }
        i += 1;
    }
    -1
}

unsafe fn free_desc(i: usize) {
    let d = disk();
    if i >= NUM {
        unsafe { panic(c"free_desc 1".as_ptr()) };
    }
    if unsafe { *(*d).free.get_unchecked(i) } != 0 {
        unsafe { panic(c"free_desc 2".as_ptr()) };
    }

    let desc = unsafe { (*d).desc.add(i) };
    unsafe {
        (*desc).addr = 0;
        (*desc).len = 0;
        (*desc).flags = 0;
        (*desc).next = 0;
        *(*d).free.get_unchecked_mut(i) = 1;
        wakeup(ptr::addr_of_mut!((*d).free).cast::<c_void>());
    }
}

unsafe fn free_chain(mut i: usize) {
    let d = disk();
    loop {
        let desc = unsafe { (*d).desc.add(i) };
        let flag = unsafe { (*desc).flags };
        let next = unsafe { (*desc).next as usize };
        unsafe { free_desc(i) };
        if flag & VRING_DESC_F_NEXT != 0 {
            i = next;
        } else {
            break;
        }
    }
}

unsafe fn alloc3_desc(idx: *mut [c_int; 3]) -> c_int {
    let mut i = 0usize;
    while i < 3 {
        let id = unsafe { alloc_desc() };
        unsafe { *(*idx).get_unchecked_mut(i) = id };
        if id < 0 {
            let mut j = 0usize;
            while j < i {
                unsafe { free_desc(*(*idx).get_unchecked(j) as usize) };
                j += 1;
            }
            return -1;
        }
        i += 1;
    }
    0
}

#[no_mangle]
pub(crate) unsafe extern "C" fn virtio_disk_init() {
    let d = disk();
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
        (*d).desc = desc;
        (*d).avail = avail;
        (*d).used = used;
    }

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
        unsafe { *(*d).free.get_unchecked_mut(i) = 1 };
        i += 1;
    }

    status |= VIRTIO_CONFIG_S_DRIVER_OK;
    unsafe { write_reg(VIRTIO_MMIO_STATUS, status) };
}

#[no_mangle]
pub(crate) unsafe extern "C" fn virtio_disk_rw(b: *mut Buf, write: c_int) {
    let d = disk();
    let sector = unsafe { (*b).blockno as u64 * (BSIZE as u64 / 512) };
    let mut guard = unsafe { (*d).vdisk_lock.lock() };

    let mut idx = [0 as c_int; 3];
    while unsafe { alloc3_desc(&mut idx) } != 0 {
        unsafe { sleep_prepare(ptr::addr_of_mut!((*d).free).cast::<c_void>()) };
        drop(guard);
        unsafe { sleep() };
        guard = unsafe { (*d).vdisk_lock.lock() };
    }

    let i0 = idx[0] as usize;
    let i1 = idx[1] as usize;
    let i2 = idx[2] as usize;

    let req = unsafe { (*d).ops.get_unchecked_mut(i0) };
    unsafe {
        req.type_ = if write != 0 {
            VIRTIO_BLK_T_OUT
        } else {
            VIRTIO_BLK_T_IN
        };
        req.reserved = 0;
        req.sector = sector;

        let desc0 = (*d).desc.add(i0);
        (*desc0).addr = req as *mut VirtioBlkReq as u64;
        (*desc0).len = core::mem::size_of::<VirtioBlkReq>() as u32;
        (*desc0).flags = VRING_DESC_F_NEXT;
        (*desc0).next = i1 as u16;

        let desc1 = (*d).desc.add(i1);
        (*desc1).addr = (*b).data.as_mut_ptr() as u64;
        (*desc1).len = BSIZE as u32;
        (*desc1).flags = if write != 0 { 0 } else { VRING_DESC_F_WRITE } | VRING_DESC_F_NEXT;
        (*desc1).next = i2 as u16;

        let info = (*d).info.get_unchecked_mut(i0);
        info.status = 0xff;
        let desc2 = (*d).desc.add(i2);
        (*desc2).addr = ptr::addr_of_mut!(info.status) as u64;
        (*desc2).len = 1;
        (*desc2).flags = VRING_DESC_F_WRITE;
        (*desc2).next = 0;

        (*b).disk = 1;
        info.b = b;

        let avail = (*d).avail;
        let slot = ((*avail).idx as usize) % NUM;
        *(*avail).ring.get_unchecked_mut(slot) = i0 as u16;
        io_fence();
        (*avail).idx = (*avail).idx.wrapping_add(1);
        io_fence();
        write_reg(VIRTIO_MMIO_QUEUE_NOTIFY, 0);

        loop {
            if ptr::read_volatile(ptr::addr_of!((*b).disk)) != 1 {
                break;
            }
            sleep_prepare(b.cast::<c_void>());
            drop(guard);
            sleep();
            guard = (*d).vdisk_lock.lock();
        }

        info.b = ptr::null_mut();
        free_chain(i0);
    }

    drop(guard);
}

#[no_mangle]
pub(crate) unsafe extern "C" fn virtio_disk_intr() {
    let d = disk();
    let guard = unsafe { (*d).vdisk_lock.lock() };

    unsafe {
        let status = read_reg(VIRTIO_MMIO_INTERRUPT_STATUS);
        write_reg(VIRTIO_MMIO_INTERRUPT_ACK, status & 0x3);
        io_fence();

        while (*d).used_idx != (*(*d).used).idx {
            io_fence();
            let slot = ((*d).used_idx as usize) % NUM;
            let id = (*(*d).used).ring.get_unchecked(slot).id as usize;
            let info = (*d).info.get_unchecked(id);

            if info.status != 0 {
                panic(c"virtio_disk_intr status".as_ptr());
            }

            let b = info.b;
            (*b).disk = 0;
            wakeup(b.cast::<c_void>());

            (*d).used_idx = (*d).used_idx.wrapping_add(1);
        }
    }

    drop(guard);
}
