//! Process-related system calls.

use crate::abi::SBRK_EAGER;
use crate::arch::trap::{ticks_chan, TICKS};
use crate::error::{Errno, KResult};
use crate::param::TRAPFRAME;
use crate::proc::process::{exit, fork, growproc, kill, wait, CurrentProc};
use crate::proc::sched::sleep_interruptible;
use crate::syscall::dispatch::{arg_addr, arg_i32};

pub(crate) fn sys_exit(current: &mut CurrentProc) -> KResult<u64> {
    let n = arg_i32(current, 0);
    exit(current, n)
}

pub(crate) fn sys_getpid(current: &mut CurrentProc) -> KResult<u64> {
    Ok(current.pid() as u64)
}

pub(crate) fn sys_fork(current: &mut CurrentProc) -> KResult<u64> {
    Ok(fork(current)? as u64)
}

pub(crate) fn sys_wait(current: &mut CurrentProc) -> KResult<u64> {
    let addr = arg_addr(current, 0);
    Ok(wait(current, addr)? as u64)
}

pub(crate) fn sys_sbrk(current: &mut CurrentProc) -> KResult<u64> {
    let (n, t) = (arg_i32(current, 0), arg_i32(current, 1));
    let addr = current.sz();

    if t == SBRK_EAGER || n < 0 {
        growproc(current, n)?;
    } else {
        let Some(new) = addr.checked_add(n as u64) else {
            return Err(Errno::Inval);
        };
        if new > TRAPFRAME {
            return Err(Errno::Inval);
        }
        current.set_sz(new);
    }

    Ok(addr)
}

pub(crate) fn sys_pause(_current: &mut CurrentProc) -> KResult<u64> {
    let n = arg_i32(_current, 0).max(0);

    let mut ticks = TICKS.lock();
    let ticks0 = *ticks;

    while ticks.wrapping_sub(ticks0) < n as u32 {
        let Some(next) = sleep_interruptible(ticks_chan(), ticks) else {
            return Err(Errno::Fault);
        };
        ticks = next;
    }

    Ok(0)
}

pub(crate) fn sys_kill(current: &mut CurrentProc) -> KResult<u64> {
    let pid = arg_i32(current, 0);
    kill(pid)?;
    Ok(0)
}

pub(crate) fn sys_uptime(_current: &mut CurrentProc) -> KResult<u64> {
    Ok(*TICKS.lock() as u64)
}
