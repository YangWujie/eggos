//! Buffer cache.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::cell::UnsafeCell;
use core::ptr::{self, read_volatile, write_volatile, NonNull};

use crate::dev::virtio_disk::virtio_disk_rw;
use crate::fs_layout::{Dinode, Dirent, Logheader, Superblock, BSIZE as BSIZE_U32};
use crate::param::NBUF;
use crate::sync::sleeplock::Sleeplock;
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
/// regardless of `Buf` field layout.
#[repr(align(8))]
struct BlockData([u8; BSIZE]);

struct Buf {
    valid: bool,
    disk: bool,
    dev: u32,
    blockno: u32,
    lock: Sleeplock,
    data: UnsafeCell<BlockData>,
}

impl Buf {
    const fn new() -> Self {
        Self {
            valid: false,
            disk: false,
            dev: 0,
            blockno: 0,
            lock: Sleeplock::new(b"buffer\0"),
            data: UnsafeCell::new(BlockData([0; BSIZE])),
        }
    }

    #[inline]
    fn data_ptr(&self) -> *mut u8 {
        self.data.get().cast::<u8>()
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
    bufs: [UnsafeCell<Buf>; NBUF],
}

// SAFETY: slot identity/refcount/LRU state is protected by `meta`, and each
// buffer's contents (`valid`, `disk`, `data`) are serialized by its per-buffer
// `Sleeplock`.
unsafe impl Sync for BufCache {}

static BCACHE: BufCache = BufCache {
    meta: SpinLock::new_with(b"bcache\0", BcacheMeta::new()),
    bufs: [const { UnsafeCell::new(Buf::new()) }; NBUF],
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BufId(usize);

impl BufId {
    #[inline]
    fn ptr(self) -> *mut Buf {
        BCACHE.bufs[self.0].get()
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

unsafe fn bget(dev: u32, blockno: u32) -> BufId {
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
            // Not cached: recycle the least recently used unused buffer.
            let mut i = meta.prev[HEAD];
            let mut victim = None;
            while i != HEAD {
                if meta.refcnt[i] == 0 {
                    meta.dev[i] = dev;
                    meta.blockno[i] = blockno;
                    meta.refcnt[i] = 1;
                    let b = BufId(i).ptr();
                    // SAFETY: `BCACHE` holds static buffers for kernel lifetime
                    // and `meta` serializes slot metadata updates while refcnt
                    // is zero; no prior holder remains.
                    unsafe {
                        (*b).dev = dev;
                        (*b).blockno = blockno;
                        (*b).valid = false;
                    }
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

    let b = id.ptr();
    // SAFETY: the slot pointer is stable in static `BCACHE` and `bget` returns
    // with the buffer's sleeplock held.
    unsafe { (*b).lock.acquire_raw() };
    id
}

/// A locked buffer returned by [`bread`].
///
/// Only exposes the sleeplock-protected block data and cache operations, so
/// concurrent metadata updates under the cache lock never alias.
/// The buffer is released automatically when the guard is dropped.
#[must_use = "the buffer is released when the guard is dropped"]
pub(crate) struct BufGuard {
    id: BufId,
}

impl BufGuard {
    #[inline]
    fn dma_handle(&self) -> DmaBlock {
        DmaBlock { id: self.id }
    }

    /// Borrow the 8-byte-aligned block payload.
    #[inline]
    pub(crate) fn data(&self) -> &[u8; BSIZE] {
        let b = self.id.ptr();
        // SAFETY: `BufGuard` holds the slot's sleeplock, which serializes
        // access to its UnsafeCell-protected data.
        unsafe { &(*(*b).data.get()).0 }
    }

    /// Mutably borrow the 8-byte-aligned block payload.
    #[inline]
    pub(crate) fn data_mut(&mut self) -> &mut [u8; BSIZE] {
        let b = self.id.ptr();
        // SAFETY: `&mut self` uniquely holds the slot's sleeplock guard, so no
        // other thread/process accesses this block data.
        unsafe { &mut (*(*b).data.get()).0 }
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
        let b = self.id.ptr();
        // SAFETY: the slot pointer is stable in static `BCACHE`, and this
        // buffer is pinned by the held `BufGuard` sleeplock.
        unsafe { (*b).blockno }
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
        // SAFETY: `DmaBlock` is created from this held `BufGuard`, so the
        // block's sleeplock remains held for the duration of the DMA request.
        unsafe { virtio_disk_rw(self.dma_handle(), true) };
    }

    fn ensure_loaded(&mut self) {
        let b = self.id.ptr();
        // SAFETY: the slot pointer is stable in static `BCACHE` and this
        // `BufGuard` holds its sleeplock.
        if !unsafe { (*b).valid } {
            // SAFETY: as above; loading reads the block into the locked buffer.
            unsafe { virtio_disk_rw(self.dma_handle(), false) };
            // SAFETY: the guard holds the sleeplock while setting the valid bit.
            unsafe { (*b).valid = true };
        }
    }
}

impl Drop for BufGuard {
    fn drop(&mut self) {
        brelse(self.id);
    }
}

pub(crate) fn bread(dev: u32, blockno: u32) -> BufGuard {
    // SAFETY: `bget` selects a refcounted buffer slot and returns with its
    // sleeplock held, which `BufGuard` releases on drop.
    let id = unsafe { bget(dev, blockno) };
    let mut guard = BufGuard { id };
    guard.ensure_loaded();
    guard
}

/// A DMA-capable handle to a locked buffer payload.
///
/// The handle is only created by the buffer cache while the buffer's sleep
/// lock is held, and is consumed by the VirtIO driver for one request.
pub(crate) struct DmaBlock {
    id: BufId,
}

impl DmaBlock {
    #[inline]
    pub(crate) fn data_addr(&self) -> u64 {
        let b = self.id.ptr();
        // SAFETY: `DmaBlock` is only created while the buffer sleeplock is held
        // and this slot lives in static `BCACHE` for the kernel lifetime.
        unsafe { (*b).data_ptr() as u64 }
    }

    #[inline]
    pub(crate) fn sector(&self) -> u64 {
        let b = self.id.ptr();
        // SAFETY: the buffer is pinned under its held sleeplock and `blockno`
        // is immutable while the guard exists.
        unsafe { (*b).blockno as u64 * (BSIZE as u64 / 512) }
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
        WaitChannel::from_non_null(NonNull::new(self.id.ptr()).expect("buffer"))
    }

    #[inline]
    pub(crate) fn mark_disk(&self, pending: bool) {
        let b = self.id.ptr();
        // SAFETY: the disk flag is shared with the VirtIO completion path and
        // accessed with volatile writes through a stable static buffer slot.
        unsafe { write_volatile(ptr::addr_of_mut!((*b).disk), pending) };
    }

    #[inline]
    pub(crate) fn disk_pending(&self) -> bool {
        let b = self.id.ptr();
        // SAFETY: the disk flag is written by interrupt context/another hart;
        // volatile reads through the stable buffer slot observe updates.
        unsafe { read_volatile(ptr::addr_of!((*b).disk)) }
    }
}

fn brelse(id: BufId) {
    let b = id.ptr();
    // SAFETY: `brelse` is called from `BufGuard::drop`, which owns the
    // sleeplock acquisition on this stable buffer slot.
    if !unsafe { (*b).lock.is_holding() } {
        panic!("brelse");
    }

    // SAFETY: the guard held the sleeplock, so release exactly that acquisition.
    unsafe { (*b).lock.release_raw() };

    let mut meta = BCACHE.meta.lock();
    meta.refcnt[id.0] -= 1;
    if meta.refcnt[id.0] == 0 {
        meta.unlink(id.0);
        meta.insert_after_head(id.0);
    }
}
