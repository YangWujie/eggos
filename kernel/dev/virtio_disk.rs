//! Driver for qemu's virtio MMIO disk device.
//!
//! Virtqueue descriptor/available/used pages and DMA request slots are owned
//! by the driver. All ring and DMA accesses are serialized by the disk lock,
//! use volatile/barrier accesses where required by the device, and reference
//! physically contiguous kernel pages that remain allocated for device lifetime.

use core::cell::UnsafeCell;
use core::ptr::{read_volatile, write_volatile};

use crate::arch::mmio::Mmio;
use crate::arch::riscv::io_fence;
use crate::fs::bio::DmaBlock;
use crate::fs_layout::BSIZE as BSIZE_U32;
use crate::param::VIRTIO0;
use crate::proc::sched::{sleep, wakeup};
use crate::sync::spinlock::SpinLock;
use crate::sync::wait::WaitChannel;

mod queue;

use queue::{VirtqDesc, Virtqueue, VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};

const NUM: usize = 8;
const BSIZE: usize = BSIZE_U32 as usize;
const REGS: Mmio = Mmio::new(VIRTIO0);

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

#[repr(u32)]
#[derive(Clone, Copy)]
enum VirtioBlkReqKind {
    In = 0,
    Out = 1,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VirtioBlkReq {
    kind: u32,
    reserved: u32,
    sector: u64,
}

const _: () = assert!(core::mem::size_of::<VirtioBlkReq>() == 16);
const _: () = assert!(core::mem::offset_of!(VirtioBlkReq, kind) == 0);
const _: () = assert!(core::mem::offset_of!(VirtioBlkReq, reserved) == 4);
const _: () = assert!(core::mem::offset_of!(VirtioBlkReq, sector) == 8);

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
    fn write_request(&self, slot: usize, kind: VirtioBlkReqKind, sector: u64) {
        // SAFETY: the disk lock selects a free slot and serializes driver
        // writes; volatile update makes the DMA-shared request visible.
        unsafe {
            write_volatile(
                self.ops[slot].get(),
                VirtioBlkReq {
                    kind: kind as u32,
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
        // SAFETY: selected slot is owned by this request under the disk lock;
        // volatile store resets the DMA-shared status byte.
        unsafe { write_volatile(self.status[slot].get(), 0xff) };
    }

    #[inline]
    fn status_addr(&self, slot: usize) -> u64 {
        self.status[slot].get() as u64
    }

    #[inline]
    fn read_status(&self, slot: usize) -> u8 {
        // SAFETY: the device wrote this slot's status before completion;
        // volatile read observes the completed DMA update.
        unsafe { read_volatile(self.status[slot].get()) }
    }
}

struct DiskState {
    queue: Option<Virtqueue>,
    inflight: [Option<DmaBlock>; NUM],
    channels: [u8; NUM],
}

// SAFETY: `DiskState` is only accessed while holding the VirtIO disk lock;
// the virtqueue pages, in-flight DMA tokens, and channel tokens refer to
// kernel addresses valid across harts.
unsafe impl Send for DiskState {}

impl DiskState {
    const fn new() -> Self {
        Self {
            queue: None,
            inflight: [const { None }; NUM],
            channels: [0; NUM],
        }
    }

    fn queue_mut(&mut self) -> &mut Virtqueue {
        self.queue.as_mut().expect("virtio disk queue")
    }

    #[inline]
    fn wait_chan(&self, slot: usize) -> WaitChannel {
        WaitChannel::from_ref(&self.channels[slot])
    }
}

struct VirtioDisk {
    dma: DmaSlots,
    state: SpinLock<DiskState>,
}

static VIRTIO_DISK: VirtioDisk = VirtioDisk {
    dma: DmaSlots::new(),
    state: SpinLock::new_with("virtio_disk", DiskState::new()),
};

static FREE_CHAN: u8 = 0;

#[inline]
fn free_chan() -> WaitChannel {
    WaitChannel::from_ref(&FREE_CHAN)
}

pub(crate) unsafe fn virtio_disk_init() {
    let mut disk = VIRTIO_DISK.state.lock();
    let mut status = 0u32;

    if REGS.read_u32(VIRTIO_MMIO_MAGIC_VALUE) != 0x7472_6976
        || REGS.read_u32(VIRTIO_MMIO_VERSION) != 2
        || REGS.read_u32(VIRTIO_MMIO_DEVICE_ID) != 2
        || REGS.read_u32(VIRTIO_MMIO_VENDOR_ID) != 0x554d_4551
    {
        panic!("could not find virtio disk");
    }

    REGS.write_u32(VIRTIO_MMIO_STATUS, status);

    status |= VIRTIO_CONFIG_S_ACKNOWLEDGE;
    REGS.write_u32(VIRTIO_MMIO_STATUS, status);
    status |= VIRTIO_CONFIG_S_DRIVER;
    REGS.write_u32(VIRTIO_MMIO_STATUS, status);

    let mut features = REGS.read_u32(VIRTIO_MMIO_DEVICE_FEATURES) as u64;
    features &= !(1 << 5);
    features &= !(1 << 7);
    features &= !(1 << 9);
    features &= !(1 << 11);
    features &= !(1 << 12);
    features &= !(1 << 27);
    features &= !(1 << 28);
    features &= !(1 << 29);
    REGS.write_u32(VIRTIO_MMIO_DRIVER_FEATURES, features as u32);

    status |= VIRTIO_CONFIG_S_FEATURES_OK;
    REGS.write_u32(VIRTIO_MMIO_STATUS, status);

    status = REGS.read_u32(VIRTIO_MMIO_STATUS);
    if status & VIRTIO_CONFIG_S_FEATURES_OK == 0 {
        panic!("virtio disk FEATURES_OK unset");
    }

    REGS.write_u32(VIRTIO_MMIO_QUEUE_SEL, 0);
    if REGS.read_u32(VIRTIO_MMIO_QUEUE_READY) != 0 {
        panic!("virtio disk should not be ready");
    }

    let max = REGS.read_u32(VIRTIO_MMIO_QUEUE_NUM_MAX);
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

    REGS.write_u32(VIRTIO_MMIO_QUEUE_NUM, NUM as u32);
    REGS.write_u32(VIRTIO_MMIO_QUEUE_DESC_LOW, desc_addr as u32);
    REGS.write_u32(VIRTIO_MMIO_QUEUE_DESC_HIGH, (desc_addr >> 32) as u32);
    REGS.write_u32(VIRTIO_MMIO_DRIVER_DESC_LOW, avail_addr as u32);
    REGS.write_u32(VIRTIO_MMIO_DRIVER_DESC_HIGH, (avail_addr >> 32) as u32);
    REGS.write_u32(VIRTIO_MMIO_DEVICE_DESC_LOW, used_addr as u32);
    REGS.write_u32(VIRTIO_MMIO_DEVICE_DESC_HIGH, (used_addr >> 32) as u32);
    REGS.write_u32(VIRTIO_MMIO_QUEUE_READY, 1);

    disk.queue = Some(queue);

    status |= VIRTIO_CONFIG_S_DRIVER_OK;
    REGS.write_u32(VIRTIO_MMIO_STATUS, status);
}

/// Submit one block request and wait for the device to complete it.
///
/// # Safety
///
/// `b.data_addr()` must be a valid physical/DMA address for `BSIZE` contiguous
/// bytes, and that backing storage must remain allocated and free of
/// conflicting CPU access for the entire call; `b`'s address and sector must
/// belong to the same block. The device reads or writes the buffer
/// asynchronously while this function sleeps, so `DmaBlock`'s snapshot fields
/// cannot enforce that contract. Callers normally obtain `b` from a `BufGuard`
/// and keep that guard and its sleeplock alive until this function returns.
pub(crate) unsafe fn virtio_disk_rw(b: DmaBlock, write: bool) {
    let sector = b.sector();
    let data_addr = b.data_addr();
    let mut disk = VIRTIO_DISK.state.lock();

    let [i0, i1, i2] = loop {
        if let Some(idx) = disk.queue_mut().alloc3_desc() {
            break idx;
        }
        disk = sleep(free_chan(), disk);
    };

    let request_kind = if write {
        VirtioBlkReqKind::Out
    } else {
        VirtioBlkReqKind::In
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

    disk.inflight[i0] = Some(b);
    let chan = disk.wait_chan(i0);

    disk.queue_mut().publish_avail(i0 as u16);
    REGS.write_u32(VIRTIO_MMIO_QUEUE_NOTIFY, 0);

    while disk.inflight[i0].is_some() {
        disk = sleep(chan, disk);
    }

    disk.queue_mut().free_chain(i0);
    wakeup(free_chan());
}

pub(crate) unsafe fn virtio_disk_intr() {
    let mut disk = VIRTIO_DISK.state.lock();

    let status = REGS.read_u32(VIRTIO_MMIO_INTERRUPT_STATUS);
    REGS.write_u32(VIRTIO_MMIO_INTERRUPT_ACK, status & 0x3);
    // SAFETY: ordering fence before inspecting device-written used entries.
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

        let Some(_block) = disk.inflight[id].take() else {
            panic!("virtio_disk_intr inflight");
        };
        wakeup(disk.wait_chan(id));
    }
}
