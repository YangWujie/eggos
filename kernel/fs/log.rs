//! Simple write-ahead logging for filesystem transactions.

use core::ffi::{c_int, c_void};
use core::ptr;

use crate::error::KResult;
use crate::fs::bio::{bread, BufGuard};
use crate::fs_layout::{Logheader, Superblock, BSIZE, LOGBLOCKS, MAXOPBLOCKS};
use crate::kprintln;
use crate::proc::process::wakeup;
use crate::string::copy_raw;
use crate::sync::spinlock::SpinLock;

fn header_len(lh: &Logheader) -> usize {
    lh.checked_len()
        .unwrap_or_else(|| panic!("invalid log header count {}", lh.n))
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
    let count = header_len(lh);
    let mut tail = 0usize;

    while tail < count {
        let dst_block = lh.block[tail];
        if recovering {
            kprintln!("recovering tail {} dst {}", tail, dst_block);
        }

        let lbuf = bread(dev, (start + tail as c_int + 1) as u32);
        let mut dbuf = bread(dev, dst_block as u32);

        unsafe {
            copy_raw(
                dbuf.data_mut().as_mut_ptr(),
                lbuf.data().as_ptr(),
                BSIZE as usize,
            );
            dbuf.write();
            if !recovering {
                dbuf.unpin();
            }
        }
        drop(lbuf);
        drop(dbuf);

        tail += 1;
    }
}

unsafe fn read_head(dev: u32, start: c_int, max_blocks: u32) -> Logheader {
    let buf = bread(dev, start as u32);
    let src = buf.data().as_ptr().cast::<Logheader>();
    let mut out = Logheader::empty();

    out.n = unsafe { (*src).n };
    let count = header_len(&out);
    for i in 0..count {
        out.block[i] = unsafe { (*src).block[i] };
    }
    if !out.validate(max_blocks) {
        panic!("initlog: invalid log header block");
    }
    out
}

unsafe fn write_head(dev: u32, start: c_int, lh: &Logheader) {
    let count = header_len(lh);
    let mut buf = bread(dev, start as u32);
    let hb = buf.data_mut().as_mut_ptr().cast::<Logheader>();

    unsafe { (*hb).n = lh.n };
    for i in 0..count {
        unsafe { (*hb).block[i] = lh.block[i] };
    }

    buf.write();
}

unsafe fn recover_from_log(dev: u32, start: c_int, max_blocks: u32) {
    let lh = unsafe { read_head(dev, start, max_blocks) };
    unsafe { install_trans(dev, start, &lh, true) };
    let empty = Logheader::empty();
    unsafe { write_head(dev, start, &empty) };
}

pub(crate) unsafe fn initlog(dev: c_int, sb: *mut Superblock) {
    if core::mem::size_of::<Logheader>() >= BSIZE as usize {
        panic!("initlog: too big logheader");
    }

    let start = unsafe { (*sb).logstart as c_int };
    let max_blocks = unsafe { (*sb).size };
    let dev = dev as u32;
    {
        let mut log = LOG.lock();
        log.start = start;
        log.dev = dev;
    }

    unsafe { recover_from_log(dev, start, max_blocks) };
}

pub(crate) unsafe fn begin_op() {
    let mut log = LOG.lock();

    loop {
        if log.committing
            || header_len(&log.lh) as c_int + (log.outstanding + 1) * MAXOPBLOCKS as c_int
                > LOGBLOCKS as c_int
        {
            log = log.sleep(log_chan());
        } else {
            log.outstanding += 1;
            break;
        }
    }
}

pub(crate) unsafe fn end_op() {
    let commit_snap = {
        let mut log = LOG.lock();

        log.outstanding -= 1;
        if log.committing {
            panic!("log.committing");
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
    let count = header_len(lh);
    let mut tail = 0usize;

    while tail < count {
        let mut to = bread(dev, (start + tail as c_int + 1) as u32);
        let from = bread(dev, lh.block[tail] as u32);

        unsafe {
            copy_raw(
                to.data_mut().as_mut_ptr(),
                from.data().as_ptr(),
                BSIZE as usize,
            );
            to.write();
        }

        tail += 1;
    }
}

unsafe fn commit(dev: u32, start: c_int, lh: &Logheader) {
    if header_len(lh) > 0 {
        unsafe { write_log(dev, start, lh) };
        unsafe { write_head(dev, start, lh) };
        unsafe { install_trans(dev, start, lh, false) };
        let empty = Logheader::empty();
        unsafe { write_head(dev, start, &empty) };
    }
}

pub(crate) fn log_write(bp: &mut BufGuard) {
    let mut log = LOG.lock();

    let count = header_len(&log.lh);
    if count >= LOGBLOCKS as usize {
        panic!("too big a transaction");
    }
    if log.outstanding < 1 {
        panic!("log_write outside of trans");
    }

    let blockno = bp.blockno();
    let mut i = 0usize;
    while i < count {
        if log.lh.block[i] == blockno as c_int {
            break;
        }
        i += 1;
    }

    log.lh.block[i] = blockno as c_int;
    if i == count {
        bp.pin();
        log.lh.n += 1;
    }
}

pub(crate) unsafe fn sys_sync() -> KResult<u64> {
    let mut log = LOG.lock();

    if log.committing || log.outstanding > 0 {
        let target = log.ncommit + 1;
        while log.ncommit < target {
            log = log.sleep(log_chan());
        }
    }

    Ok(0)
}
