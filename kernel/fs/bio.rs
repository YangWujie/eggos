//! Buffer cache.

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::ptr::{self, read_volatile, write_volatile};

use crate::dev::virtio_disk::virtio_disk_rw;
use crate::fs_layout::BSIZE as BSIZE_U32;
use crate::param::NBUF;
use crate::sync::sleeplock::{acquiresleep, holdingsleep, releasesleep, Sleeplock};
use crate::sync::spinlock::SpinLock;

const BSIZE: usize = BSIZE_U32 as usize;
const HEAD: usize = NBUF;

/// 8-byte aligned sector buffer so on-disk struct casts (`Dinode`, `u32`,
/// `Logheader`) are always properly aligned regardless of `Buf` field layout.
#[repr(align(8))]
struct BlockData([u8; BSIZE]);

struct Buf {
    idx: usize,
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
            idx: 0,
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

pub(crate) unsafe fn binit() {
    let mut meta = BCACHE.meta.lock();
    meta.prev[HEAD] = HEAD;
    meta.next[HEAD] = HEAD;

    for i in 0..NBUF {
        let b = BCACHE.bufs[i].get();
        unsafe { (*b).idx = i };
        meta.insert_after_head(i);
    }
}

unsafe fn bget(dev: u32, blockno: u32) -> *mut Buf {
    let idx = {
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
            i
        } else {
            // Not cached: recycle the least recently used unused buffer.
            let mut i = meta.prev[HEAD];
            let mut victim = None;
            while i != HEAD {
                if meta.refcnt[i] == 0 {
                    meta.dev[i] = dev;
                    meta.blockno[i] = blockno;
                    meta.refcnt[i] = 1;
                    let b = BCACHE.bufs[i].get();
                    unsafe {
                        (*b).dev = dev;
                        (*b).blockno = blockno;
                        (*b).valid = false;
                    }
                    victim = Some(i);
                    break;
                }
                i = meta.prev[i];
            }

            match victim {
                Some(i) => i,
                None => {
                    drop(meta);
                    panic!("bget: no buffers");
                }
            }
        }
    };

    let b = BCACHE.bufs[idx].get();
    unsafe { acquiresleep(ptr::addr_of!((*b).lock)) };
    b
}

/// A locked buffer returned by [`bread`].
///
/// Only exposes the sleeplock-protected block data and cache operations, so
/// concurrent metadata updates under the cache lock never alias.
/// The buffer is released automatically when the guard is dropped.
#[must_use = "the buffer is released when the guard is dropped"]
pub(crate) struct BufGuard {
    b: *mut Buf,
}

impl BufGuard {
    #[inline]
    fn dma_handle(&self) -> DmaBlock {
        DmaBlock { b: self.b }
    }

    /// Borrow the 8-byte-aligned block payload.
    #[inline]
    pub(crate) fn data(&self) -> &[u8; BSIZE] {
        unsafe { &(*(*self.b).data.get()).0 }
    }

    /// Mutably borrow the 8-byte-aligned block payload.
    #[inline]
    pub(crate) fn data_mut(&mut self) -> &mut [u8; BSIZE] {
        unsafe { &mut (*(*self.b).data.get()).0 }
    }

    #[inline]
    pub(crate) fn blockno(&self) -> u32 {
        unsafe { (*self.b).blockno }
    }

    /// Pin this buffer in the cache (used by the write-ahead log).
    pub(crate) fn pin(&mut self) {
        let idx = unsafe { (*self.b).idx };
        let mut meta = BCACHE.meta.lock();
        meta.refcnt[idx] += 1;
    }

    /// Drop a pin previously acquired with [`BufGuard::pin`].
    pub(crate) fn unpin(&mut self) {
        let idx = unsafe { (*self.b).idx };
        let mut meta = BCACHE.meta.lock();
        if meta.refcnt[idx] == 0 {
            panic!("bunpin");
        }
        meta.refcnt[idx] -= 1;
    }

    /// Write the block payload to the disk.
    pub(crate) fn write(&mut self) {
        unsafe { virtio_disk_rw(self.dma_handle(), true) };
    }

    fn ensure_loaded(&mut self) {
        if !unsafe { (*self.b).valid } {
            unsafe { virtio_disk_rw(self.dma_handle(), false) };
            unsafe { (*self.b).valid = true };
        }
    }
}

impl Drop for BufGuard {
    fn drop(&mut self) {
        unsafe { brelse(self.b) };
    }
}

pub(crate) fn bread(dev: u32, blockno: u32) -> BufGuard {
    let b = unsafe { bget(dev, blockno) };
    let mut guard = BufGuard { b };
    guard.ensure_loaded();
    guard
}

/// A DMA-capable handle to a locked buffer payload.
///
/// The handle is only created by the buffer cache while the buffer's sleep
/// lock is held, and is consumed by the VirtIO driver for one request.
pub(crate) struct DmaBlock {
    b: *mut Buf,
}

impl DmaBlock {
    #[inline]
    pub(crate) fn data_addr(&self) -> u64 {
        unsafe { (*self.b).data_ptr() as u64 }
    }

    #[inline]
    pub(crate) fn sector(&self) -> u64 {
        unsafe { (*self.b).blockno as u64 * (BSIZE as u64 / 512) }
    }

    #[inline]
    pub(crate) fn into_wait(self) -> DmaWait {
        DmaWait { b: self.b }
    }
}

/// A copyable wait token for a buffer with an outstanding DMA request.
#[derive(Clone, Copy)]
pub(crate) struct DmaWait {
    b: *mut Buf,
}

impl DmaWait {
    #[inline]
    pub(crate) fn chan(&self) -> *mut c_void {
        self.b.cast()
    }

    #[inline]
    pub(crate) fn mark_disk(&self, pending: bool) {
        unsafe { write_volatile(ptr::addr_of_mut!((*self.b).disk), pending) };
    }

    #[inline]
    pub(crate) fn disk_pending(&self) -> bool {
        unsafe { read_volatile(ptr::addr_of!((*self.b).disk)) }
    }
}

unsafe fn brelse(b: *mut Buf) {
    if !unsafe { holdingsleep(ptr::addr_of!((*b).lock)) } {
        panic!("brelse");
    }

    let idx = unsafe { (*b).idx };
    unsafe { releasesleep(ptr::addr_of!((*b).lock)) };

    let mut meta = BCACHE.meta.lock();
    meta.refcnt[idx] -= 1;
    if meta.refcnt[idx] == 0 {
        meta.unlink(idx);
        meta.insert_after_head(idx);
    }
}
