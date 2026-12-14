//! Process-related system calls.

use core::ffi::{c_int, c_void};
use core::ptr;

use crate::proc::{growproc, kexit, kfork, killed, kkill, kwait, myproc, sleep, sleep_prepare};
use crate::syscall::{argaddr, argint};
use crate::trap::{ticks, TICKS_LOCK};

const SBRK_EAGER: c_int = 1;
const MAXVA: u64 = 1 << 38;
const PGSIZE: u64 = 4096;
const TRAPFRAME: u64 = MAXVA - 2 * PGSIZE;

#[inline]
unsafe fn read_ticks() -> u32 {
    unsafe { ptr::read_volatile(ptr::addr_of!(ticks)) }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn sys_exit() -> u64 {
    let mut n = 0 as c_int;
    unsafe { argint(0, &mut n) };
    unsafe { kexit(n) }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn sys_getpid() -> u64 {
    unsafe { (*myproc()).pid as u64 }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn sys_fork() -> u64 {
    unsafe { kfork() as u64 }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn sys_wait() -> u64 {
    let mut p = 0u64;
    unsafe { argaddr(0, &mut p) };
    unsafe { kwait(p) as u64 }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn sys_sbrk() -> u64 {
    let mut n = 0 as c_int;
    let mut t = 0 as c_int;
    unsafe {
        argint(0, &mut n);
        argint(1, &mut t);
    }

    let p = unsafe { myproc() };
    let addr = unsafe { (*p).sz };

    if t == SBRK_EAGER || n < 0 {
        if unsafe { growproc(n) } < 0 {
            return u64::MAX;
        }
    } else {
        let new = addr.wrapping_add(n as i64 as u64);
        if new < addr {
            return u64::MAX;
        }
        if new > TRAPFRAME {
            return u64::MAX;
        }
        unsafe { (*p).sz = new };
    }

    addr
}

#[no_mangle]
pub(crate) unsafe extern "C" fn sys_pause() -> u64 {
    let mut n = 0 as c_int;
    unsafe { argint(0, &mut n) };
    if n < 0 {
        n = 0;
    }

    let mut guard = TICKS_LOCK.lock();
    let ticks0 = unsafe { read_ticks() };

    while unsafe { read_ticks() }.wrapping_sub(ticks0) < n as u32 {
        if unsafe { killed(myproc()) } != 0 {
            drop(guard);
            return u64::MAX;
        }

        unsafe { sleep_prepare(ptr::addr_of_mut!(ticks).cast::<c_void>()) };
        drop(guard);
        unsafe { sleep() };
        guard = TICKS_LOCK.lock();
    }

    drop(guard);
    0
}

#[no_mangle]
pub(crate) unsafe extern "C" fn sys_kill() -> u64 {
    let mut pid = 0 as c_int;
    unsafe { argint(0, &mut pid) };
    unsafe { kkill(pid) as u64 }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn sys_uptime() -> u64 {
    let _guard = TICKS_LOCK.lock();
    unsafe { read_ticks() as u64 }
}
