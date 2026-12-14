//! Simple write-ahead logging for filesystem transactions.

use core::ffi::{c_int, c_void};
use core::ptr;

use crate::dev::printk::{panic, printk};
use crate::error::KResult;
use crate::fs::bio::{bpin, bread, bunpin, bwrite, Buf};
use crate::fs::vfs::{Superblock, BSIZE, LOGBLOCKS, MAXOPBLOCKS};
use crate::proc::process::{sleep, sleep_prepare, wakeup};
use crate::string::copy_raw;
use crate::sync::spinlock::SpinLock;

#[repr(C)]
#[derive(Clone, Copy)]
struct Logheader {
    n: c_int,
    block: [c_int; LOGBLOCKS as usize],
}

impl Logheader {
    const fn empty() -> Self {
        Self {
            n: 0,
            block: [0; LOGBLOCKS as usize],
        }
    }
}

struct LogState {
    start: c_int,
    outstanding: c_int,
    committing: bool,
    dev: u32,
    ncommit: c_int,
    lh: Logheader,
}

impl LogState {
    const fn new() -> Self {
        Self {
            start: 0,
            outstanding: 0,
            committing: false,
            dev: 0,
            ncommit: 0,
            lh: Logheader::empty(),
        }
    }
}

const _: () = assert!(core::mem::size_of::<Superblock>() == 32);
const _: () = assert!(core::mem::size_of::<Logheader>() < BSIZE as usize);

static LOG: SpinLock<LogState> = SpinLock::new_with(b"log\0", LogState::new());
static LOG_CHAN: u8 = 0;

#[inline]
fn log_chan() -> *mut c_void {
    ptr::addr_of!(LOG_CHAN) as *mut c_void
}

unsafe fn install_trans(dev: u32, start: c_int, lh: &Logheader, recovering: bool) {
    let mut tail = 0 as c_int;

    while tail < lh.n {
        let dst_block = unsafe { *lh.block.get_unchecked(tail as usize) };
        if recovering {
            unsafe {
                printk(c"recovering tail %d dst %d\n".as_ptr(), tail, dst_block);
            }
        }

        let lbuf = bread(dev, (start + tail + 1) as u32);
        let mut dbuf = bread(dev, dst_block as u32);

        unsafe {
            copy_raw(
                dbuf.data_mut().as_mut_ptr(),
                lbuf.data().as_ptr(),
                BSIZE as usize,
            );
            bwrite(dbuf.as_ptr());
            if !recovering {
                bunpin(dbuf.as_ptr());
            }
        }
        drop(lbuf);
        drop(dbuf);

        tail += 1;
    }
}

unsafe fn read_head(dev: u32, start: c_int) -> Logheader {
    let buf = bread(dev, start as u32);
    let src = buf.data().as_ptr().cast::<Logheader>();
    let mut out = Logheader::empty();

    out.n = unsafe { (*src).n };
    let mut i = 0 as c_int;
    while i < out.n {
        unsafe {
            *out.block.get_unchecked_mut(i as usize) = *(*src).block.get_unchecked(i as usize);
        }
        i += 1;
    }
    out
}

unsafe fn write_head(dev: u32, start: c_int, lh: &Logheader) {
    let mut buf = bread(dev, start as u32);
    let hb = buf.data_mut().as_mut_ptr().cast::<Logheader>();

    unsafe { (*hb).n = lh.n };
    let mut i = 0 as c_int;
    while i < lh.n {
        unsafe {
            *(*hb).block.get_unchecked_mut(i as usize) = *lh.block.get_unchecked(i as usize);
        }
        i += 1;
    }

    unsafe {
        bwrite(buf.as_ptr());
    }
}

unsafe fn recover_from_log(dev: u32, start: c_int) {
    let lh = unsafe { read_head(dev, start) };
    unsafe { install_trans(dev, start, &lh, true) };
    let empty = Logheader::empty();
    unsafe { write_head(dev, start, &empty) };
}

#[no_mangle]
pub(crate) unsafe extern "C" fn initlog(dev: c_int, sb: *mut Superblock) {
    if core::mem::size_of::<Logheader>() >= BSIZE as usize {
        unsafe { panic(c"initlog: too big logheader".as_ptr()) };
    }

    let start = unsafe { (*sb).logstart as c_int };
    let dev = dev as u32;
    {
        let mut log = LOG.lock();
        log.start = start;
        log.dev = dev;
    }

    unsafe { recover_from_log(dev, start) };
}

#[no_mangle]
pub(crate) unsafe extern "C" fn begin_op() {
    let mut log = LOG.lock();

    loop {
        if log.committing
            || log.lh.n + (log.outstanding + 1) * MAXOPBLOCKS as c_int > LOGBLOCKS as c_int
        {
            unsafe { sleep_prepare(log_chan()) };
            drop(log);
            unsafe { sleep() };
            log = LOG.lock();
        } else {
            log.outstanding += 1;
            break;
        }
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn end_op() {
    let commit_snap = {
        let mut log = LOG.lock();

        log.outstanding -= 1;
        if log.committing {
            unsafe { panic(c"log.committing".as_ptr()) };
        }

        if log.outstanding == 0 {
            log.committing = true;
            Some((log.dev, log.start, log.lh))
        } else {
            unsafe { wakeup(log_chan()) };
            None
        }
    };

    if let Some((dev, start, lh)) = commit_snap {
        unsafe { commit(dev, start, &lh) };
        let mut log = LOG.lock();
        log.lh.n = 0;
        log.committing = false;
        log.ncommit += 1;
        unsafe { wakeup(log_chan()) };
    }
}

/// A write-ahead-log transaction.
///
/// Begins a transaction on construction and calls `end_op` on drop.
#[must_use = "the transaction ends when the guard is dropped"]
pub(crate) struct Txn(());

impl Txn {
    pub(crate) fn begin() -> Txn {
        unsafe { begin_op() };
        Txn(())
    }
}

impl Drop for Txn {
    fn drop(&mut self) {
        unsafe { end_op() };
    }
}

unsafe fn write_log(dev: u32, start: c_int, lh: &Logheader) {
    let mut tail = 0 as c_int;

    while tail < lh.n {
        let mut to = bread(dev, (start + tail + 1) as u32);
        let from = bread(dev, unsafe { *lh.block.get_unchecked(tail as usize) }
            as u32);

        unsafe {
            copy_raw(
                to.data_mut().as_mut_ptr(),
                from.data().as_ptr(),
                BSIZE as usize,
            );
            bwrite(to.as_ptr());
        }

        tail += 1;
    }
}

unsafe fn commit(dev: u32, start: c_int, lh: &Logheader) {
    if lh.n > 0 {
        unsafe { write_log(dev, start, lh) };
        unsafe { write_head(dev, start, lh) };
        unsafe { install_trans(dev, start, lh, false) };
        let empty = Logheader::empty();
        unsafe { write_head(dev, start, &empty) };
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn log_write(b: *mut Buf) {
    let mut log = LOG.lock();

    if log.lh.n >= LOGBLOCKS as c_int {
        unsafe { panic(c"too big a transaction".as_ptr()) };
    }
    if log.outstanding < 1 {
        unsafe { panic(c"log_write outside of trans".as_ptr()) };
    }

    let blockno = unsafe { (*b).blockno };
    let mut i = 0 as c_int;
    while i < log.lh.n {
        if unsafe { *log.lh.block.get_unchecked(i as usize) } == blockno as c_int {
            break;
        }
        i += 1;
    }

    unsafe {
        *log.lh.block.get_unchecked_mut(i as usize) = blockno as c_int;
    }
    if i == log.lh.n {
        unsafe { bpin(b) };
        log.lh.n += 1;
    }
}

pub(crate) unsafe fn sys_sync() -> KResult<u64> {
    let mut log = LOG.lock();

    if log.committing || log.outstanding > 0 {
        let target = log.ncommit + 1;
        loop {
            if log.ncommit >= target {
                break;
            }
            unsafe { sleep_prepare(log_chan()) };
            drop(log);
            unsafe { sleep() };
            log = LOG.lock();
        }
    }

    Ok(0)
}
