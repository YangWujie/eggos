//! Process-related system calls.

#![warn(clippy::undocumented_unsafe_blocks)]

use crate::abi::SBRK_EAGER;
use crate::arch::trap::{ticks_chan, TICKS};
use crate::error::{Errno, KResult};
use crate::param::TRAPFRAME;
use crate::proc::process::{exit, fork, growproc, kill, myproc, wait};
use crate::syscall::dispatch::{arg_addr, arg_i32};

pub(crate) unsafe fn sys_exit() -> KResult<u64> {
    // SAFETY: syscall argument fetch from the current trapframe.
    let n = unsafe { arg_i32(0) };
    // SAFETY: exit runs in current process context and never returns.
    unsafe { exit(n) }
}

pub(crate) unsafe fn sys_getpid() -> KResult<u64> {
    // SAFETY: syscall runs in current process context.
    Ok(unsafe { myproc() }.pid() as u64)
}

pub(crate) unsafe fn sys_fork() -> KResult<u64> {
    // SAFETY: fork runs in current process context while holding no locks
    // that would be inherited incorrectly.
    Ok(unsafe { fork()? } as u64)
}

pub(crate) unsafe fn sys_wait() -> KResult<u64> {
    // SAFETY: syscall argument fetch from the current trapframe.
    let p = unsafe { arg_addr(0) };
    // SAFETY: wait runs in current process context.
    Ok(unsafe { wait(p)? } as u64)
}

pub(crate) unsafe fn sys_sbrk() -> KResult<u64> {
    // SAFETY: syscall arguments fetched from the current trapframe.
    let (n, t) = unsafe { (arg_i32(0), arg_i32(1)) };

    // SAFETY: syscall runs in current process context.
    let mut p = unsafe { myproc() };
    let addr = p.sz();

    if t == SBRK_EAGER || n < 0 {
        // SAFETY: growproc changes only the current process's page table/size.
        unsafe { growproc(n)? };
    } else {
        let Some(new) = addr.checked_add(n as u64) else {
            return Err(Errno::Inval);
        };
        if new > TRAPFRAME {
            return Err(Errno::Inval);
        }
        p.set_sz(new);
    }

    Ok(addr)
}

pub(crate) unsafe fn sys_pause() -> KResult<u64> {
    // SAFETY: syscall argument fetch from the current trapframe.
    let n = unsafe { arg_i32(0) }.max(0);

    let mut ticks = TICKS.lock();
    let ticks0 = *ticks;

    while ticks.wrapping_sub(ticks0) < n as u32 {
        // SAFETY: pause runs in current process context.
        if unsafe { myproc() }.killed() {
            return Err(Errno::Fault);
        }

        ticks = ticks.sleep(ticks_chan());
    }

    Ok(0)
}

pub(crate) unsafe fn sys_kill() -> KResult<u64> {
    // SAFETY: syscall argument fetch from the current trapframe.
    let pid = unsafe { arg_i32(0) };
    // SAFETY: kill scans process slots under each process lock.
    unsafe { kill(pid)? };
    Ok(0)
}

pub(crate) unsafe fn sys_uptime() -> KResult<u64> {
    Ok(*TICKS.lock() as u64)
}
