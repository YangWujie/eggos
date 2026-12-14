//! Simple write-ahead logging for filesystem transactions.

use core::ffi::{c_int, c_void};
use core::ptr;

use crate::dev::printk::{panic, printk};
use crate::error::KResult;
use crate::fs::bio::{bpin, bread, bunpin, bwrite, Buf};
use crate::proc::process::{sleep, sleep_prepare, wakeup};
use crate::string::copy_raw;
use crate::sync::spinlock::SpinLock;

const BSIZE: usize = 1024;
const MAXOPBLOCKS: c_int = 10;
const LOGBLOCKS: usize = 30;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Superblock {
    pub(crate) magic: u32,
    pub(crate) size: u32,
    pub(crate) nblocks: u32,
    pub(crate) ninodes: u32,
    pub(crate) nlog: u32,
    pub(crate) logstart: u32,
    pub(crate) inodestart: u32,
    pub(crate) bmapstart: u32,
}

impl Superblock {
    pub(crate) const fn new() -> Self {
        Self {
            magic: 0,
            size: 0,
            nblocks: 0,
            ninodes: 0,
            nlog: 0,
            logstart: 0,
            inodestart: 0,
            bmapstart: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Logheader {
    n: c_int,
    block: [c_int; LOGBLOCKS],
}

struct Log {
    lock: SpinLock,
    start: c_int,
    outstanding: c_int,
    committing: c_int,
    dev: c_int,
    ncommit: c_int,
    lh: Logheader,
}

impl Log {
    const fn new() -> Self {
        Self {
            lock: SpinLock::new(b"log\0"),
            start: 0,
            outstanding: 0,
            committing: 0,
            dev: 0,
            ncommit: 0,
            lh: Logheader {
                n: 0,
                block: [0; LOGBLOCKS],
            },
        }
    }
}

const _: () = assert!(core::mem::size_of::<Superblock>() == 32);
const _: () = assert!(core::mem::size_of::<Logheader>() < BSIZE);

static mut LOG: Log = Log::new();

#[inline]
fn log_ptr() -> *mut Log {
    ptr::addr_of_mut!(LOG)
}

#[inline]
fn log_chan() -> *mut c_void {
    log_ptr().cast::<c_void>()
}

unsafe fn install_trans(recovering: c_int) {
    let log = unsafe { &mut *log_ptr() };
    let mut tail = 0 as c_int;

    while tail < log.lh.n {
        if recovering != 0 {
            unsafe {
                printk(
                    c"recovering tail %d dst %d\n".as_ptr(),
                    tail,
                    *log.lh.block.get_unchecked(tail as usize),
                );
            }
        }

        let lbuf = bread(log.dev as u32, (log.start + tail + 1) as u32);
        let mut dbuf = bread(
            log.dev as u32,
            unsafe { *log.lh.block.get_unchecked(tail as usize) } as u32,
        );

        unsafe {
            copy_raw(dbuf.data.as_mut_ptr(), lbuf.data.as_ptr(), BSIZE);
            bwrite(dbuf.as_ptr());
            if recovering == 0 {
                bunpin(dbuf.as_ptr());
            }
        }
        drop(lbuf);
        drop(dbuf);

        tail += 1;
    }
}

unsafe fn read_head() {
    let log = unsafe { &mut *log_ptr() };
    let buf = bread(log.dev as u32, log.start as u32);
    let lh = buf.data.as_ptr() as *const Logheader;

    log.lh.n = unsafe { (*lh).n };
    let mut i = 0 as c_int;
    while i < log.lh.n {
        unsafe {
            *log.lh.block.get_unchecked_mut(i as usize) = *(*lh).block.get_unchecked(i as usize);
        }
        i += 1;
    }
}

unsafe fn write_head() {
    let log = unsafe { &mut *log_ptr() };
    let mut buf = bread(log.dev as u32, log.start as u32);
    let hb = buf.data.as_mut_ptr() as *mut Logheader;

    unsafe { (*hb).n = log.lh.n };
    let mut i = 0 as c_int;
    while i < log.lh.n {
        unsafe {
            *(*hb).block.get_unchecked_mut(i as usize) = *log.lh.block.get_unchecked(i as usize)
        };
        i += 1;
    }

    unsafe {
        bwrite(buf.as_ptr());
    }
}

unsafe fn recover_from_log() {
    unsafe { read_head() };
    unsafe { install_trans(1) };
    unsafe { (*log_ptr()).lh.n = 0 };
    unsafe { write_head() };
}

#[no_mangle]
pub(crate) unsafe extern "C" fn initlog(dev: c_int, sb: *mut Superblock) {
    if core::mem::size_of::<Logheader>() >= BSIZE {
        unsafe { panic(c"initlog: too big logheader".as_ptr()) };
    }

    let log = unsafe { &mut *log_ptr() };
    log.start = unsafe { (*sb).logstart as c_int };
    log.dev = dev;

    unsafe { recover_from_log() };
}

#[no_mangle]
pub(crate) unsafe extern "C" fn begin_op() {
    let log = unsafe { &mut *log_ptr() };
    let mut guard = log.lock.lock();

    loop {
        if log.committing != 0
            || log.lh.n + (log.outstanding + 1) * MAXOPBLOCKS > LOGBLOCKS as c_int
        {
            unsafe { sleep_prepare(log_chan()) };
            drop(guard);
            unsafe { sleep() };
            guard = log.lock.lock();
        } else {
            log.outstanding += 1;
            drop(guard);
            break;
        }
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn end_op() {
    let log = unsafe { &mut *log_ptr() };
    let guard = log.lock.lock();
    let mut do_commit = false;

    log.outstanding -= 1;
    if log.committing != 0 {
        unsafe { panic(c"log.committing".as_ptr()) };
    }

    if log.outstanding == 0 {
        do_commit = true;
        log.committing = 1;
    } else {
        unsafe { wakeup(log_chan()) };
    }
    drop(guard);

    if do_commit {
        unsafe { commit() };
        let guard = log.lock.lock();
        log.committing = 0;
        log.ncommit += 1;
        unsafe { wakeup(log_chan()) };
        drop(guard);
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

unsafe fn write_log() {
    let log = unsafe { &mut *log_ptr() };
    let mut tail = 0 as c_int;

    while tail < log.lh.n {
        let mut to = bread(log.dev as u32, (log.start + tail + 1) as u32);
        let from = bread(
            log.dev as u32,
            unsafe { *log.lh.block.get_unchecked(tail as usize) } as u32,
        );

        unsafe {
            copy_raw(to.data.as_mut_ptr(), from.data.as_ptr(), BSIZE);
            bwrite(to.as_ptr());
        }

        tail += 1;
    }
}

unsafe fn commit() {
    let log = unsafe { &mut *log_ptr() };

    if log.lh.n > 0 {
        unsafe { write_log() };
        unsafe { write_head() };
        unsafe { install_trans(0) };
        log.lh.n = 0;
        unsafe { write_head() };
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn log_write(b: *mut Buf) {
    let log = unsafe { &mut *log_ptr() };
    let guard = log.lock.lock();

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

    drop(guard);
}

pub(crate) unsafe fn sys_sync() -> KResult<u64> {
    let log = unsafe { &mut *log_ptr() };
    let mut guard = log.lock.lock();

    if log.committing != 0 || log.outstanding > 0 {
        let target = log.ncommit + 1;
        loop {
            if log.ncommit >= target {
                break;
            }
            unsafe { sleep_prepare(log_chan()) };
            drop(guard);
            unsafe { sleep() };
            guard = log.lock.lock();
        }
    }

    drop(guard);
    Ok(0)
}
