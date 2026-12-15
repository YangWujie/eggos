//! Buffer cache.

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::ptr::{self, read_volatile, write_volatile};

use crate::dev::virtio_disk::virtio_disk_rw;
use crate::fs_layout::{Dinode, Dirent, Logheader, Superblock, BSIZE as BSIZE_U32};
use crate::param::NBUF;
use crate::sync::sleeplock::{acquiresleep, holdingsleep, releasesleep, Sleeplock};
use crate::sync::spinlock::SpinLock;

const BSIZE: usize = BSIZE_U32 as usize;
const HEAD: usize = NBUF;

/// On-disk values that can be read from and written to a cached block.
pub(crate) trait BlockValue: Copy {}

impl BlockValue for u32 {}
impl BlockValue for Dinode {}
impl BlockValue for Dirent {}
impl BlockValue for Superblock {}
impl BlockValue for Logheader {}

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
    unsafe { acquiresleep(ptr::addr_of!((*b).lock)) };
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
        unsafe { &(*(*b).data.get()).0 }
    }

    /// Mutably borrow the 8-byte-aligned block payload.
    #[inline]
    pub(crate) fn data_mut(&mut self) -> &mut [u8; BSIZE] {
        let b = self.id.ptr();
        unsafe { &mut (*(*b).data.get()).0 }
    }

    /// Read a typed value from the block at byte offset `offset`.
    pub(crate) fn read_at<T: BlockValue>(&self, offset: usize) -> T {
        let size = core::mem::size_of::<T>();
        let end = offset.checked_add(size).expect("block read overflow");
        assert!(end <= BSIZE, "block read out of bounds");
        unsafe { ptr::read_unaligned(self.data().as_ptr().add(offset).cast::<T>()) }
    }

    /// Write a typed value into the block at byte offset `offset`.
    pub(crate) fn write_at<T: BlockValue>(&mut self, offset: usize, value: T) {
        let size = core::mem::size_of::<T>();
        let end = offset.checked_add(size).expect("block write overflow");
        assert!(end <= BSIZE, "block write out of bounds");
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
        unsafe { virtio_disk_rw(self.dma_handle(), true) };
    }

    fn ensure_loaded(&mut self) {
        let b = self.id.ptr();
        if !unsafe { (*b).valid } {
            unsafe { virtio_disk_rw(self.dma_handle(), false) };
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
        unsafe { (*b).data_ptr() as u64 }
    }

    #[inline]
    pub(crate) fn sector(&self) -> u64 {
        let b = self.id.ptr();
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
    pub(crate) fn chan(&self) -> *mut c_void {
        self.id.ptr().cast::<c_void>()
    }

    #[inline]
    pub(crate) fn mark_disk(&self, pending: bool) {
        let b = self.id.ptr();
        unsafe { write_volatile(ptr::addr_of_mut!((*b).disk), pending) };
    }

    #[inline]
    pub(crate) fn disk_pending(&self) -> bool {
        let b = self.id.ptr();
        unsafe { read_volatile(ptr::addr_of!((*b).disk)) }
    }
}

fn brelse(id: BufId) {
    let b = id.ptr();
    if !unsafe { holdingsleep(ptr::addr_of!((*b).lock)) } {
        panic!("brelse");
    }

    unsafe { releasesleep(ptr::addr_of!((*b).lock)) };

    let mut meta = BCACHE.meta.lock();
    meta.refcnt[id.0] -= 1;
    if meta.refcnt[id.0] == 0 {
        meta.unlink(id.0);
        meta.insert_after_head(id.0);
    }
}
