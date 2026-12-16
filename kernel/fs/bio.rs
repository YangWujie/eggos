//! Buffer cache.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::dev::virtio_disk::virtio_disk_rw;
use crate::fs_layout::{Dinode, Dirent, Logheader, Superblock, BSIZE as BSIZE_U32};
use crate::param::NBUF;
use crate::sync::sleeplock::{SleepGuard, Sleeplock};
use crate::sync::spinlock::SpinLock;
use crate::sync::wait::WaitChannel;

const BSIZE: usize = BSIZE_U32 as usize;
const HEAD: usize = NBUF;

/// On-disk values that can be read from and written to a cached block.
///
/// # Safety
///
/// Implementors must be fixed-size on-disk integer/record types with no
/// padding or invalid bit patterns, so any byte pattern read from disk is a
/// valid `T` and writing `T` initializes all bytes.
pub(crate) unsafe trait BlockValue: Copy {}

// SAFETY: fixed-size integer/on-disk structures with no padding.
unsafe impl BlockValue for u32 {}
// SAFETY: fixed-size on-disk inode record with no padding.
unsafe impl BlockValue for Dinode {}
// SAFETY: fixed-size on-disk directory entry with no padding.
unsafe impl BlockValue for Dirent {}
// SAFETY: fixed-size on-disk superblock with no padding.
unsafe impl BlockValue for Superblock {}
// SAFETY: fixed-size on-disk log header with no padding.
unsafe impl BlockValue for Logheader {}

/// 8-byte aligned sector buffer so on-disk structs are always properly aligned
/// regardless of `BufData` field layout.
#[repr(align(8))]
struct BlockData([u8; BSIZE]);

struct BufData {
    valid: bool,
    dev: u32,
    blockno: u32,
    data: BlockData,
}

struct Buf {
    lock: Sleeplock<BufData>,
    disk: AtomicBool,
}

impl Buf {
    const fn new() -> Self {
        Self {
            lock: Sleeplock::new_with(
                b"buffer\0",
                BufData {
                    valid: false,
                    dev: 0,
                    blockno: 0,
                    data: BlockData([0; BSIZE]),
                },
            ),
            disk: AtomicBool::new(false),
        }
    }
}

struct BcacheMeta {
    dev: [u32; NBUF],
    blockno: [u32; NBUF],
    refcnt: [u32; NBUF],
    prev: [usize; NBUF + 1],
    next: [usize; NBUF + 1],
}

impl BcacheMeta {
    const fn new() -> Self {
        Self {
            dev: [0; NBUF],
            blockno: [0; NBUF],
            refcnt: [0; NBUF],
            prev: [HEAD; NBUF + 1],
            next: [HEAD; NBUF + 1],
        }
    }

    fn insert_after_head(&mut self, i: usize) {
        let first = self.next[HEAD];
        self.next[i] = first;
        self.prev[i] = HEAD;
        self.prev[first] = i;
        self.next[HEAD] = i;
    }

    fn unlink(&mut self, i: usize) {
        let p = self.prev[i];
        let n = self.next[i];
        self.next[p] = n;
        self.prev[n] = p;
    }
}

struct BufCache {
    meta: SpinLock<BcacheMeta>,
    bufs: [Buf; NBUF],
}

static BCACHE: BufCache = BufCache {
    meta: SpinLock::new_with(b"bcache\0", BcacheMeta::new()),
    bufs: [const { Buf::new() }; NBUF],
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BufId(usize);

impl BufId {
    #[inline]
    fn slot(self) -> &'static Buf {
        &BCACHE.bufs[self.0]
    }
}

pub(crate) unsafe fn binit() {
    let mut meta = BCACHE.meta.lock();
    meta.prev[HEAD] = HEAD;
    meta.next[HEAD] = HEAD;

    for i in 0..NBUF {
        meta.insert_after_head(i);
    }
}

fn bget(dev: u32, blockno: u32) -> BufGuard {
    let id = {
        let mut meta = BCACHE.meta.lock();

        // Is the block already cached?
        let mut i = meta.next[HEAD];
        let mut hit = None;
        while i != HEAD {
            if meta.dev[i] == dev && meta.blockno[i] == blockno {
                meta.refcnt[i] += 1;
                hit = Some(i);
                break;
            }
            i = meta.next[i];
        }

        if let Some(i) = hit {
            BufId(i)
        } else {
            // Not cached: recycle the least recently used unused buffer. Only
            // cache metadata is updated here; the slot's `BufData` is not
            // touched until its sleeplock is held and `ensure_loaded` reloads
            // it below (in `bread`).
            let mut i = meta.prev[HEAD];
            let mut victim = None;
            while i != HEAD {
                if meta.refcnt[i] == 0 {
                    meta.dev[i] = dev;
                    meta.blockno[i] = blockno;
                    meta.refcnt[i] = 1;
                    victim = Some(BufId(i));
                    break;
                }
                i = meta.prev[i];
            }

            match victim {
                Some(id) => id,
                None => {
                    drop(meta);
                    panic!("bget: no buffers");
                }
            }
        }
    };

    BufGuard {
        id,
        lock: id.slot().lock.lock(),
    }
}

/// A locked buffer returned by [`bread`].
///
/// Holds the slot's [`Sleeplock<BufData>`] guard, so the block payload and
/// cache fields are only accessed while the sleeplock is held. The buffer is
/// released automatically when the guard is dropped.
#[must_use = "the buffer is released when the guard is dropped"]
pub(crate) struct BufGuard {
    id: BufId,
    lock: SleepGuard<'static, BufData>,
}

impl BufGuard {
    fn dma_handle(&self) -> DmaBlock {
        let data_ptr = self.lock.data_ptr();
        // SAFETY: this guard holds the sleeplock, so `data_ptr` points to a
        // live `BufData`; `addr_of!` computes the payload field address
        // without creating a reference to it.
        let addr = unsafe { ptr::addr_of!((*data_ptr).data).cast::<u8>() as u64 };
        DmaBlock {
            id: self.id,
            addr,
            sector: self.lock.blockno as u64 * (BSIZE as u64 / 512),
        }
    }

    /// Borrow the 8-byte-aligned block payload.
    #[inline]
    pub(crate) fn data(&self) -> &[u8; BSIZE] {
        &self.lock.data.0
    }

    /// Mutably borrow the 8-byte-aligned block payload.
    #[inline]
    pub(crate) fn data_mut(&mut self) -> &mut [u8; BSIZE] {
        &mut self.lock.data.0
    }

    /// Read a typed value from the block at byte offset `offset`.
    pub(crate) fn read_at<T: BlockValue>(&self, offset: usize) -> T {
        let size = core::mem::size_of::<T>();
        let end = offset.checked_add(size).expect("block read overflow");
        assert!(end <= BSIZE, "block read out of bounds");
        // SAFETY: the bounds check above keeps the unaligned read inside the
        // block buffer; `BlockValue` types accept arbitrary byte patterns.
        unsafe { ptr::read_unaligned(self.data().as_ptr().add(offset).cast::<T>()) }
    }

    /// Write a typed value into the block at byte offset `offset`.
    pub(crate) fn write_at<T: BlockValue>(&mut self, offset: usize, value: T) {
        let size = core::mem::size_of::<T>();
        let end = offset.checked_add(size).expect("block write overflow");
        assert!(end <= BSIZE, "block write out of bounds");
        // SAFETY: the bounds check above keeps the unaligned write inside the
        // block buffer; `&mut self` excludes aliasing accesses.
        unsafe {
            ptr::write_unaligned(self.data_mut().as_mut_ptr().add(offset).cast::<T>(), value)
        };
    }

    /// Zero the whole block payload.
    pub(crate) fn zero(&mut self) {
        self.data_mut().fill(0);
    }

    /// Copy the whole block payload from another locked buffer.
    pub(crate) fn copy_from(&mut self, src: &BufGuard) {
        self.data_mut().copy_from_slice(src.data());
    }

    #[inline]
    pub(crate) fn blockno(&self) -> u32 {
        self.lock.blockno
    }

    /// Pin this buffer in the cache (used by the write-ahead log).
    pub(crate) fn pin(&mut self) {
        let mut meta = BCACHE.meta.lock();
        meta.refcnt[self.id.0] += 1;
    }

    /// Drop a pin previously acquired with [`BufGuard::pin`].
    pub(crate) fn unpin(&mut self) {
        let mut meta = BCACHE.meta.lock();
        if meta.refcnt[self.id.0] == 0 {
            panic!("bunpin");
        }
        meta.refcnt[self.id.0] -= 1;
    }

    /// Write the block payload to the disk.
    pub(crate) fn write(&mut self) {
        // SAFETY: `DmaBlock` is created from this held guard, so the
        // block's sleeplock remains held for the duration of the DMA request.
        unsafe { virtio_disk_rw(self.dma_handle(), true) };
    }

    fn ensure_loaded(&mut self, dev: u32, blockno: u32) {
        if !self.lock.valid || self.lock.dev != dev || self.lock.blockno != blockno {
            self.lock.dev = dev;
            self.lock.blockno = blockno;
            self.lock.valid = false;
            // SAFETY: loading reads into the locked buffer; `dma_handle`
            // snapshots only the payload address/sector, so no reference to
            // `BufData` is held across the DMA wait.
            unsafe { virtio_disk_rw(self.dma_handle(), false) };
            self.lock.valid = true;
        }
    }
}

impl Drop for BufGuard {
    fn drop(&mut self) {
        let mut meta = BCACHE.meta.lock();
        if meta.refcnt[self.id.0] == 0 {
            panic!("brelse");
        }
        meta.refcnt[self.id.0] -= 1;
        if meta.refcnt[self.id.0] == 0 {
            meta.unlink(self.id.0);
            meta.insert_after_head(self.id.0);
        }
        // The `SleepGuard` field drops after this body, releasing the
        // sleeplock.
    }
}

pub(crate) fn bread(dev: u32, blockno: u32) -> BufGuard {
    let mut guard = bget(dev, blockno);
    guard.ensure_loaded(dev, blockno);
    guard
}

/// A DMA-capable handle to a locked buffer payload.
///
/// The handle is only created by the buffer cache while the buffer's sleep
/// lock is held, snapshots the payload address and sector, and is consumed by
/// the VirtIO driver for one request. The creating `BufGuard` remains alive
/// (holding the sleeplock) for the duration of the request.
pub(crate) struct DmaBlock {
    id: BufId,
    addr: u64,
    sector: u64,
}

impl DmaBlock {
    #[inline]
    pub(crate) fn data_addr(&self) -> u64 {
        self.addr
    }

    #[inline]
    pub(crate) fn sector(&self) -> u64 {
        self.sector
    }

    #[inline]
    pub(crate) fn into_wait(self) -> DmaWait {
        DmaWait { id: self.id }
    }
}

/// A copyable wait token for a buffer with an outstanding DMA request.
#[derive(Clone, Copy)]
pub(crate) struct DmaWait {
    id: BufId,
}

impl DmaWait {
    #[inline]
    pub(crate) fn chan(&self) -> WaitChannel {
        WaitChannel::from_ref(self.id.slot())
    }

    #[inline]
    pub(crate) fn mark_disk(&self, pending: bool) {
        self.id.slot().disk.store(pending, Ordering::Release);
    }

    #[inline]
    pub(crate) fn disk_pending(&self) -> bool {
        self.id.slot().disk.load(Ordering::Acquire)
    }
}
