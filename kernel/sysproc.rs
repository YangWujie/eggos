//! Process-related system calls.

use core::ffi::{c_int, c_void};
use core::ptr;

use crate::error::{Errno, KResult};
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

pub(crate) unsafe fn sys_exit() -> KResult<u64> {
    let mut n = 0 as c_int;
    unsafe { argint(0, &mut n) };
    unsafe { kexit(n) }
}

pub(crate) unsafe fn sys_getpid() -> KResult<u64> {
    Ok(unsafe { (*myproc()).pid as u64 })
}

pub(crate) unsafe fn sys_fork() -> KResult<u64> {
    let pid = unsafe { kfork() };
    if pid < 0 {
        Err(Errno::NoMem)
    } else {
        Ok(pid as u64)
    }
}

pub(crate) unsafe fn sys_wait() -> KResult<u64> {
    let mut p = 0u64;
    unsafe { argaddr(0, &mut p) };
    let pid = unsafe { kwait(p) };
    if pid < 0 {
        Err(Errno::Fault)
    } else {
        Ok(pid as u64)
    }
}

pub(crate) unsafe fn sys_sbrk() -> KResult<u64> {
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
            return Err(Errno::NoMem);
        }
    } else {
        let new = addr.wrapping_add(n as i64 as u64);
        if new < addr {
            return Err(Errno::Inval);
        }
        if new > TRAPFRAME {
            return Err(Errno::Inval);
        }
        unsafe { (*p).sz = new };
    }

    Ok(addr)
}

pub(crate) unsafe fn sys_pause() -> KResult<u64> {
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
            return Err(Errno::Fault);
        }

        unsafe { sleep_prepare(ptr::addr_of_mut!(ticks).cast::<c_void>()) };
        drop(guard);
        unsafe { sleep() };
        guard = TICKS_LOCK.lock();
    }

    drop(guard);
    Ok(0)
}

pub(crate) unsafe fn sys_kill() -> KResult<u64> {
    let mut pid = 0 as c_int;
    unsafe { argint(0, &mut pid) };
    let r = unsafe { kkill(pid) };
    if r < 0 {
        Err(Errno::Inval)
    } else {
        Ok(r as u64)
    }
}

pub(crate) unsafe fn sys_uptime() -> KResult<u64> {
    let _guard = TICKS_LOCK.lock();
    Ok(unsafe { read_ticks() as u64 })
}
