//! Buffer cache.

use core::cell::UnsafeCell;
use core::ffi::c_int;
use core::ptr;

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
pub(crate) struct BlockData(pub(crate) [u8; BSIZE]);

pub struct Buf {
    idx: usize,
    pub(crate) valid: c_int,
    pub(crate) disk: c_int,
    pub(crate) dev: u32,
    pub(crate) blockno: u32,
    pub(crate) lock: Sleeplock,
    pub(crate) data: UnsafeCell<BlockData>,
}

impl Buf {
    const fn new() -> Self {
        Self {
            idx: 0,
            valid: 0,
            disk: 0,
            dev: 0,
            blockno: 0,
            lock: Sleeplock::new(b"buffer\0"),
            data: UnsafeCell::new(BlockData([0; BSIZE])),
        }
    }

    /// Raw pointer to the 8-byte-aligned block data buffer.
    #[inline]
    pub(crate) fn data_ptr(&self) -> *mut u8 {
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

struct BufPool([UnsafeCell<Buf>; NBUF]);

// SAFETY: slot identity/refcount/LRU state is protected by `BCACHE_META`, and
// each buffer's contents (`valid`, `disk`, `data`) are serialized by its
// per-buffer `Sleeplock`.
unsafe impl Sync for BufPool {}

static BCACHE_META: SpinLock<BcacheMeta> = SpinLock::new_with(b"bcache\0", BcacheMeta::new());
static BUFS: BufPool = BufPool([const { UnsafeCell::new(Buf::new()) }; NBUF]);

#[no_mangle]
pub(crate) unsafe extern "C" fn binit() {
    let mut meta = BCACHE_META.lock();
    meta.prev[HEAD] = HEAD;
    meta.next[HEAD] = HEAD;

    for i in 0..NBUF {
        unsafe { (*BUFS.0[i].get()).idx = i };
        meta.insert_after_head(i);
    }
}

unsafe fn bget(dev: u32, blockno: u32) -> *mut Buf {
    let idx = {
        let mut meta = BCACHE_META.lock();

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
                    let b = BUFS.0[i].get();
                    unsafe {
                        (*b).dev = dev;
                        (*b).blockno = blockno;
                        (*b).valid = 0;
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

    let b = BUFS.0[idx].get();
    unsafe { acquiresleep(ptr::addr_of!((*b).lock)) };
    b
}

/// A locked buffer returned by [`bread`].
///
/// Only exposes the sleeplock-protected block data (never `&mut Buf`), so
/// concurrent `bcache` metadata updates under `BCACHE_META` never alias.
/// The buffer is released automatically when the guard is dropped.
#[must_use = "the buffer is released when the guard is dropped"]
pub(crate) struct BufGuard {
    b: *mut Buf,
}

impl BufGuard {
    pub(crate) fn as_ptr(&self) -> *mut Buf {
        self.b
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
}

impl Drop for BufGuard {
    fn drop(&mut self) {
        unsafe { brelse(self.b) };
    }
}

pub(crate) fn bread(dev: u32, blockno: u32) -> BufGuard {
    let b = unsafe { bget(dev, blockno) };
    if unsafe { (*b).valid } == 0 {
        unsafe { virtio_disk_rw(b, 0) };
        unsafe { (*b).valid = 1 };
    }
    BufGuard { b }
}

pub(crate) unsafe fn bwrite(b: *mut Buf) {
    if !unsafe { holdingsleep(ptr::addr_of!((*b).lock)) } {
        panic!("bwrite");
    }
    unsafe { virtio_disk_rw(b, 1) };
}

pub(crate) unsafe fn brelse(b: *mut Buf) {
    if !unsafe { holdingsleep(ptr::addr_of!((*b).lock)) } {
        panic!("brelse");
    }

    let idx = unsafe { (*b).idx };
    unsafe { releasesleep(ptr::addr_of!((*b).lock)) };

    let mut meta = BCACHE_META.lock();
    meta.refcnt[idx] -= 1;
    if meta.refcnt[idx] == 0 {
        meta.unlink(idx);
        meta.insert_after_head(idx);
    }
}

pub(crate) unsafe fn bpin(b: *mut Buf) {
    let idx = unsafe { (*b).idx };
    let mut meta = BCACHE_META.lock();
    meta.refcnt[idx] += 1;
}

pub(crate) unsafe fn bunpin(b: *mut Buf) {
    let idx = unsafe { (*b).idx };
    let mut meta = BCACHE_META.lock();
    meta.refcnt[idx] -= 1;
}
