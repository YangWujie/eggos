//! Simple write-ahead logging for filesystem transactions.

use core::ffi::c_int;
use core::marker::PhantomData;

use crate::error::KResult;
use crate::fs::bio::{bread, BufGuard};
use crate::fs_layout::{Logheader, Superblock, BSIZE, LOGBLOCKS, MAXOPBLOCKS};
use crate::kprintln;
use crate::proc::process::CurrentProc;
use crate::proc::sched::{sleep, wakeup};
use crate::sync::spinlock::SpinLock;
use crate::sync::wait::WaitChannel;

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
fn log_chan() -> WaitChannel {
    WaitChannel::from_ref(&LOG_CHAN)
}

fn install_trans(dev: u32, start: c_int, lh: &Logheader, recovering: bool) {
    let count = header_len(lh);
    let mut tail = 0usize;

    while tail < count {
        let dst_block = lh.block[tail];
        if recovering {
            kprintln!("recovering tail {} dst {}", tail, dst_block);
        }

        let lbuf = bread(dev, (start + tail as c_int + 1) as u32);
        let mut dbuf = bread(dev, dst_block as u32);

        dbuf.copy_from(&lbuf);
        dbuf.write();
        if !recovering {
            dbuf.unpin();
        }
        drop(lbuf);
        drop(dbuf);

        tail += 1;
    }
}

fn read_head(dev: u32, start: c_int, max_blocks: u32) -> Logheader {
    let buf = bread(dev, start as u32);
    let out = buf.read_at::<Logheader>(0);
    let _ = header_len(&out);
    if !out.validate(max_blocks) {
        panic!("initlog: invalid log header block");
    }
    out
}

fn write_head(dev: u32, start: c_int, lh: &Logheader) {
    let count = header_len(lh);
    let mut buf = bread(dev, start as u32);
    let mut header = buf.read_at::<Logheader>(0);

    header.n = lh.n;
    for i in 0..count {
        header.block[i] = lh.block[i];
    }

    buf.write_at(0, header);
    buf.write();
}

fn recover_from_log(dev: u32, start: c_int, max_blocks: u32) {
    let lh = read_head(dev, start, max_blocks);
    install_trans(dev, start, &lh, true);
    let empty = Logheader::empty();
    write_head(dev, start, &empty);
}

pub(crate) fn initlog(dev: c_int, sb: &Superblock) {
    if core::mem::size_of::<Logheader>() >= BSIZE as usize {
        panic!("initlog: too big logheader");
    }

    let start = sb.logstart as c_int;
    let max_blocks = sb.size;
    let dev = dev as u32;
    {
        let mut log = LOG.lock();
        log.start = start;
        log.dev = dev;
    }

    recover_from_log(dev, start, max_blocks);
}

pub(crate) fn begin_op() {
    let mut log = LOG.lock();

    loop {
        if log.committing
            || header_len(&log.lh) as c_int + (log.outstanding + 1) * MAXOPBLOCKS as c_int
                > LOGBLOCKS as c_int
        {
            log = sleep(log_chan(), log);
        } else {
            log.outstanding += 1;
            break;
        }
    }
}

pub(crate) fn end_op() {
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
            wakeup(log_chan());
            None
        }
    };

    if let Some((dev, start, lh)) = commit_snap {
        commit(dev, start, &lh);
        let mut log = LOG.lock();
        log.lh.n = 0;
        log.committing = false;
        log.ncommit += 1;
        wakeup(log_chan());
    }
}

/// A write-ahead-log transaction.
///
/// Begins a transaction on construction and calls `end_op` on drop.
#[must_use = "the transaction ends when the guard is dropped"]
pub(crate) struct Txn(());

impl Txn {
    pub(crate) fn begin() -> Txn {
        begin_op();
        Txn(())
    }

    /// Borrow a transaction capability for mutating VFS operations.
    #[inline]
    pub(crate) fn access(&self) -> TxnAccess<'_> {
        TxnAccess {
            _borrow: PhantomData,
        }
    }
}

impl Drop for Txn {
    fn drop(&mut self) {
        end_op();
    }
}

/// Proof that a log transaction is active.
///
/// Normal callers obtain this from [`Txn::access`]; the runtime-checked
/// constructor exists only for the `iput` Drop path.
#[derive(Clone, Copy)]
pub(crate) struct TxnAccess<'a> {
    _borrow: PhantomData<&'a Txn>,
}

impl TxnAccess<'_> {
    /// Construct a runtime-checked transaction capability for the `iput` Drop path.
    ///
    /// # Safety
    ///
    /// Only the documented `iput` / inode-release Drop path may use this after
    /// confirming that its caller has an active transaction. Normal code must
    /// pass `&Txn` to the checked APIs.
    pub(crate) unsafe fn runtime_checked() -> Self {
        Self {
            _borrow: PhantomData,
        }
    }
}

fn write_log(dev: u32, start: c_int, lh: &Logheader) {
    let count = header_len(lh);
    let mut tail = 0usize;

    while tail < count {
        let mut to = bread(dev, (start + tail as c_int + 1) as u32);
        let from = bread(dev, lh.block[tail] as u32);

        to.copy_from(&from);
        to.write();

        tail += 1;
    }
}

fn commit(dev: u32, start: c_int, lh: &Logheader) {
    if header_len(lh) > 0 {
        write_log(dev, start, lh);
        write_head(dev, start, lh);
        install_trans(dev, start, lh, false);
        let empty = Logheader::empty();
        write_head(dev, start, &empty);
    }
}

pub(crate) fn log_write(bp: &mut BufGuard, txn: &Txn) {
    log_write_with_access(bp, txn.access());
}

pub(super) fn log_write_with_access(bp: &mut BufGuard, _access: TxnAccess<'_>) {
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

pub(crate) fn sys_sync(_current: &mut CurrentProc) -> KResult<u64> {
    let mut log = LOG.lock();

    if log.committing || log.outstanding > 0 {
        let target = log.ncommit + 1;
        while log.ncommit < target {
            log = sleep(log_chan(), log);
        }
    }

    Ok(0)
}
