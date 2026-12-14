//! Process-related system calls.

use crate::abi::SBRK_EAGER;
use crate::arch::trap::{ticks_chan, TICKS};
use crate::error::{Errno, KResult};
use crate::param::TRAPFRAME;
use crate::proc::process::{exit, fork, growproc, kill, killed, myproc, wait};
use crate::syscall::dispatch::{arg_addr, arg_i32};

pub(crate) unsafe fn sys_exit() -> KResult<u64> {
    let n = unsafe { arg_i32(0) };
    unsafe { exit(n) }
}

pub(crate) unsafe fn sys_getpid() -> KResult<u64> {
    Ok(unsafe { (*myproc()).pid as u64 })
}

pub(crate) unsafe fn sys_fork() -> KResult<u64> {
    Ok(unsafe { fork()? } as u64)
}

pub(crate) unsafe fn sys_wait() -> KResult<u64> {
    let p = unsafe { arg_addr(0) };
    Ok(unsafe { wait(p)? } as u64)
}

pub(crate) unsafe fn sys_sbrk() -> KResult<u64> {
    let n = unsafe { arg_i32(0) };
    let t = unsafe { arg_i32(1) };

    let p = unsafe { myproc() };
    let addr = unsafe { (*p).sz };

    if t == SBRK_EAGER || n < 0 {
        unsafe { growproc(n)? };
    } else {
        let new = addr.wrapping_add(n as i64 as u64);
        if new < addr || new > TRAPFRAME {
            return Err(Errno::Inval);
        }
        unsafe { (*p).sz = new };
    }

    Ok(addr)
}

pub(crate) unsafe fn sys_pause() -> KResult<u64> {
    let n = unsafe { arg_i32(0) }.max(0);

    let mut ticks = TICKS.lock();
    let ticks0 = *ticks;

    while ticks.wrapping_sub(ticks0) < n as u32 {
        if unsafe { killed(myproc()) } {
            return Err(Errno::Fault);
        }

        ticks = ticks.sleep(ticks_chan());
    }

    Ok(0)
}

pub(crate) unsafe fn sys_kill() -> KResult<u64> {
    let pid = unsafe { arg_i32(0) };
    unsafe { kill(pid)? };
    Ok(0)
}

pub(crate) unsafe fn sys_uptime() -> KResult<u64> {
    Ok(*TICKS.lock() as u64)
}
