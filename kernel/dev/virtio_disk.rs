//! Driver for qemu's virtio MMIO disk device.

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::ptr::{self, read_volatile, write_volatile, NonNull};

use crate::arch::riscv::io_fence;
use crate::fs::bio::{DmaBlock, DmaWait};
use crate::fs_layout::BSIZE as BSIZE_U32;
use crate::mm::kalloc::kalloc;
use crate::param::VIRTIO0;
use crate::proc::process::wakeup;
use crate::string::fill_raw;
use crate::sync::spinlock::SpinLock;

const NUM: usize = 8;
const BSIZE: usize = BSIZE_U32 as usize;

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

// SAFETY: slot ownership is serialized by the VirtIO disk lock (a slot is
// written by the driver only before notifying the device and read after
// completion), and DMA-shared fields are accessed with volatile operations.
unsafe impl Sync for DmaSlots {}

impl DmaSlots {
    const fn new() -> Self {
        Self {
            ops: [const {
                UnsafeCell::new(VirtioBlkReq {
                    kind: 0,
                    reserved: 0,
                    sector: 0,
                })
            }; NUM],
            status: [const { UnsafeCell::new(0) }; NUM],
        }
    }

    #[inline]
    fn write_request(&self, slot: usize, kind: u32, sector: u64) {
        unsafe {
            write_volatile(
                self.ops[slot].get(),
                VirtioBlkReq {
                    kind,
                    reserved: 0,
                    sector,
                },
            );
        }
    }

    #[inline]
    fn request_addr(&self, slot: usize) -> u64 {
        self.ops[slot].get() as u64
    }

    #[inline]
    fn clear_status(&self, slot: usize) {
        unsafe { write_volatile(self.status[slot].get(), 0xff) };
    }

    #[inline]
    fn status_addr(&self, slot: usize) -> u64 {
        self.status[slot].get() as u64
    }

    #[inline]
    fn read_status(&self, slot: usize) -> u8 {
        unsafe { read_volatile(self.status[slot].get()) }
    }
}

/// Owned virtqueue pages and descriptor-ring state.
///
/// All methods require exclusive access through the disk lock guard, which is
/// enforced by keeping this type private to the driver and inside `DiskState`.
struct Virtqueue {
    desc: NonNull<VirtqDesc>,
    avail: NonNull<VirtqAvail>,
    used: NonNull<VirtqUsed>,
    free: [bool; NUM],
    used_idx: u16,
}

impl Virtqueue {
    fn allocate() -> Self {
        let Some(desc) = (unsafe { kalloc() }).map(|p| p.cast::<VirtqDesc>()) else {
            panic!("virtio disk kalloc");
        };
        let Some(avail) = (unsafe { kalloc() }).map(|p| p.cast::<VirtqAvail>()) else {
            panic!("virtio disk kalloc");
        };
        let Some(used) = (unsafe { kalloc() }).map(|p| p.cast::<VirtqUsed>()) else {
            panic!("virtio disk kalloc");
        };

        unsafe {
            fill_raw(desc.as_ptr().cast::<u8>(), 0, 4096);
            fill_raw(avail.as_ptr().cast::<u8>(), 0, 4096);
            fill_raw(used.as_ptr().cast::<u8>(), 0, 4096);
        }

        Self {
            desc,
            avail,
            used,
            free: [true; NUM],
            used_idx: 0,
        }
    }

    #[inline]
    fn desc_addr(&self) -> u64 {
        self.desc.as_ptr() as u64
    }

    #[inline]
    fn avail_addr(&self) -> u64 {
        self.avail.as_ptr() as u64
    }

    #[inline]
    fn used_addr(&self) -> u64 {
        self.used.as_ptr() as u64
    }

    fn alloc_desc(&mut self) -> Option<usize> {
        for (i, slot) in self.free.iter_mut().enumerate() {
            if *slot {
                *slot = false;
                return Some(i);
            }
        }
        None
    }

    fn write_desc(&mut self, i: usize, desc: VirtqDesc) {
        if i >= NUM {
            panic!("virtio desc index");
        }
        unsafe { write_volatile(self.desc.as_ptr().add(i), desc) };
    }

    fn read_desc(&self, i: usize) -> VirtqDesc {
        if i >= NUM {
            panic!("virtio desc index");
        }
        unsafe { read_volatile(self.desc.as_ptr().add(i)) }
    }

    fn free_desc(&mut self, i: usize) {
        if i >= NUM {
            panic!("free_desc 1");
        }
        if self.free[i] {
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
        self.free[i] = true;
        unsafe { wakeup(free_chan()) };
    }

    fn free_chain(&mut self, mut i: usize) {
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

    fn alloc3_desc(&mut self) -> Option<[usize; 3]> {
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

    fn publish_avail(&mut self, head: u16) {
        if head as usize >= NUM {
            panic!("virtio avail head");
        }
        unsafe {
            let avail = self.avail.as_ptr();
            let avail_idx = read_volatile(ptr::addr_of!((*avail).idx));
            let slot = (avail_idx as usize) % NUM;
            write_volatile(
                ptr::addr_of_mut!((*avail).ring).cast::<u16>().add(slot),
                head,
            );
            io_fence();
            write_volatile(ptr::addr_of_mut!((*avail).idx), avail_idx.wrapping_add(1));
            io_fence();
        }
    }

    fn next_used(&mut self) -> Option<VirtqUsedElem> {
        unsafe {
            let used = self.used.as_ptr();
            if self.used_idx == read_volatile(ptr::addr_of!((*used).idx)) {
                return None;
            }
            io_fence();
            let slot = (self.used_idx as usize) % NUM;
            let elem = read_volatile(
                ptr::addr_of!((*used).ring)
                    .cast::<VirtqUsedElem>()
                    .add(slot),
            );
            self.used_idx = self.used_idx.wrapping_add(1);
            Some(elem)
        }
    }
}

struct DiskState {
    queue: Option<Virtqueue>,
    inflight: [Option<DmaWait>; NUM],
}

// SAFETY: `DiskState` is only accessed while holding the VirtIO disk lock;
// the virtqueue pages and DMA wait tokens refer to kernel physical addresses
// valid across harts.
unsafe impl Send for DiskState {}

impl DiskState {
    const fn new() -> Self {
        Self {
            queue: None,
            inflight: [None; NUM],
        }
    }

    fn queue_mut(&mut self) -> &mut Virtqueue {
        self.queue.as_mut().expect("virtio disk queue")
    }
}

struct VirtioDisk {
    dma: DmaSlots,
    state: SpinLock<DiskState>,
}

static VIRTIO_DISK: VirtioDisk = VirtioDisk {
    dma: DmaSlots::new(),
    state: SpinLock::new_with(b"virtio_disk\0", DiskState::new()),
};

static FREE_CHAN: u8 = 0;

#[inline]
fn free_chan() -> *mut c_void {
    ptr::addr_of!(FREE_CHAN) as *mut c_void
}

/// MMIO register access confined to this driver.
struct Mmio;

impl Mmio {
    #[inline]
    fn read(reg: usize) -> u32 {
        unsafe { read_volatile((VIRTIO0 + reg) as *const u32) }
    }

    #[inline]
    fn write(reg: usize, value: u32) {
        unsafe { write_volatile((VIRTIO0 + reg) as *mut u32, value) };
    }
}

pub(crate) unsafe fn virtio_disk_init() {
    let mut disk = VIRTIO_DISK.state.lock();
    let mut status = 0u32;

    if Mmio::read(VIRTIO_MMIO_MAGIC_VALUE) != 0x7472_6976
        || Mmio::read(VIRTIO_MMIO_VERSION) != 2
        || Mmio::read(VIRTIO_MMIO_DEVICE_ID) != 2
        || Mmio::read(VIRTIO_MMIO_VENDOR_ID) != 0x554d_4551
    {
        panic!("could not find virtio disk");
    }

    Mmio::write(VIRTIO_MMIO_STATUS, status);

    status |= VIRTIO_CONFIG_S_ACKNOWLEDGE;
    Mmio::write(VIRTIO_MMIO_STATUS, status);
    status |= VIRTIO_CONFIG_S_DRIVER;
    Mmio::write(VIRTIO_MMIO_STATUS, status);

    let mut features = Mmio::read(VIRTIO_MMIO_DEVICE_FEATURES) as u64;
    features &= !(1 << 5);
    features &= !(1 << 7);
    features &= !(1 << 9);
    features &= !(1 << 11);
    features &= !(1 << 12);
    features &= !(1 << 27);
    features &= !(1 << 28);
    features &= !(1 << 29);
    Mmio::write(VIRTIO_MMIO_DRIVER_FEATURES, features as u32);

    status |= VIRTIO_CONFIG_S_FEATURES_OK;
    Mmio::write(VIRTIO_MMIO_STATUS, status);

    status = Mmio::read(VIRTIO_MMIO_STATUS);
    if status & VIRTIO_CONFIG_S_FEATURES_OK == 0 {
        panic!("virtio disk FEATURES_OK unset");
    }

    Mmio::write(VIRTIO_MMIO_QUEUE_SEL, 0);
    if Mmio::read(VIRTIO_MMIO_QUEUE_READY) != 0 {
        panic!("virtio disk should not be ready");
    }

    let max = Mmio::read(VIRTIO_MMIO_QUEUE_NUM_MAX);
    if max == 0 {
        panic!("virtio disk has no queue 0");
    }
    if max < NUM as u32 {
        panic!("virtio disk max queue too short");
    }

    let queue = Virtqueue::allocate();
    let desc_addr = queue.desc_addr();
    let avail_addr = queue.avail_addr();
    let used_addr = queue.used_addr();

    Mmio::write(VIRTIO_MMIO_QUEUE_NUM, NUM as u32);
    Mmio::write(VIRTIO_MMIO_QUEUE_DESC_LOW, desc_addr as u32);
    Mmio::write(VIRTIO_MMIO_QUEUE_DESC_HIGH, (desc_addr >> 32) as u32);
    Mmio::write(VIRTIO_MMIO_DRIVER_DESC_LOW, avail_addr as u32);
    Mmio::write(VIRTIO_MMIO_DRIVER_DESC_HIGH, (avail_addr >> 32) as u32);
    Mmio::write(VIRTIO_MMIO_DEVICE_DESC_LOW, used_addr as u32);
    Mmio::write(VIRTIO_MMIO_DEVICE_DESC_HIGH, (used_addr >> 32) as u32);
    Mmio::write(VIRTIO_MMIO_QUEUE_READY, 1);

    disk.queue = Some(queue);

    status |= VIRTIO_CONFIG_S_DRIVER_OK;
    Mmio::write(VIRTIO_MMIO_STATUS, status);
}

pub(crate) unsafe fn virtio_disk_rw(b: DmaBlock, write: bool) {
    let sector = b.sector();
    let data_addr = b.data_addr();
    let wait = b.into_wait();
    let mut disk = VIRTIO_DISK.state.lock();

    let [i0, i1, i2] = loop {
        if let Some(idx) = disk.queue_mut().alloc3_desc() {
            break idx;
        }
        disk = disk.sleep(free_chan());
    };

    let request_kind = if write {
        VIRTIO_BLK_T_OUT
    } else {
        VIRTIO_BLK_T_IN
    };
    VIRTIO_DISK.dma.write_request(i0, request_kind, sector);
    let req_addr = VIRTIO_DISK.dma.request_addr(i0);
    let status_addr = VIRTIO_DISK.dma.status_addr(i0);
    VIRTIO_DISK.dma.clear_status(i0);

    {
        let queue = disk.queue_mut();
        queue.write_desc(
            i0,
            VirtqDesc {
                addr: req_addr,
                len: core::mem::size_of::<VirtioBlkReq>() as u32,
                flags: VRING_DESC_F_NEXT,
                next: i1 as u16,
            },
        );
        queue.write_desc(
            i1,
            VirtqDesc {
                addr: data_addr,
                len: BSIZE as u32,
                flags: if write { 0 } else { VRING_DESC_F_WRITE } | VRING_DESC_F_NEXT,
                next: i2 as u16,
            },
        );
        queue.write_desc(
            i2,
            VirtqDesc {
                addr: status_addr,
                len: 1,
                flags: VRING_DESC_F_WRITE,
                next: 0,
            },
        );
    }

    wait.mark_disk(true);
    disk.inflight[i0] = Some(wait);

    disk.queue_mut().publish_avail(i0 as u16);
    Mmio::write(VIRTIO_MMIO_QUEUE_NOTIFY, 0);

    while wait.disk_pending() {
        disk = disk.sleep(wait.chan());
    }

    disk.inflight[i0] = None;
    disk.queue_mut().free_chain(i0);
}

pub(crate) unsafe fn virtio_disk_intr() {
    let mut disk = VIRTIO_DISK.state.lock();

    let status = Mmio::read(VIRTIO_MMIO_INTERRUPT_STATUS);
    Mmio::write(VIRTIO_MMIO_INTERRUPT_ACK, status & 0x3);
    unsafe { io_fence() };

    while let Some(elem) = disk.queue_mut().next_used() {
        let id = elem.id as usize;
        if id >= NUM {
            panic!("virtio_disk_intr id");
        }
        let status_byte = VIRTIO_DISK.dma.read_status(id);
        if status_byte != 0 {
            panic!("virtio_disk_intr status");
        }

        let Some(wait) = disk.inflight[id] else {
            panic!("virtio_disk_intr inflight");
        };
        wait.mark_disk(false);
        unsafe { wakeup(wait.chan()) };
    }
}
