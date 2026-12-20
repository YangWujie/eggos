//! System-call argument fetching and dispatch.

use core::ffi::c_int;

use crate::abi::{
    SYS_CHDIR, SYS_CLOSE, SYS_DUP, SYS_EXEC, SYS_EXIT, SYS_FORK, SYS_FSTAT, SYS_GETPID, SYS_KILL,
    SYS_LINK, SYS_MKDIR, SYS_MKNOD, SYS_OPEN, SYS_PAUSE, SYS_PIPE, SYS_READ, SYS_SBRK, SYS_SYNC,
    SYS_UNLINK, SYS_UPTIME, SYS_WAIT, SYS_WRITE,
};
use crate::error::{Errno, KResult};
use crate::kprintln;
use crate::mm::UserAddr;
use crate::proc::process::CurrentProc;
use crate::string::cstr_as_str;

type SyscallFn = fn(&mut CurrentProc) -> KResult<u64>;

use crate::fs::log::sys_sync;
use crate::syscall::sysfile::{
    sys_chdir, sys_close, sys_dup, sys_exec, sys_fstat, sys_link, sys_mkdir, sys_mknod, sys_open,
    sys_pipe, sys_read, sys_unlink, sys_write,
};
use crate::syscall::sysproc::{
    sys_exit, sys_fork, sys_getpid, sys_kill, sys_pause, sys_sbrk, sys_uptime, sys_wait,
};

static SYSCALLS: [Option<SyscallFn>; 23] = {
    let mut table: [Option<SyscallFn>; 23] = [None; 23];
    table[SYS_FORK] = Some(sys_fork);
    table[SYS_EXIT] = Some(sys_exit);
    table[SYS_WAIT] = Some(sys_wait);
    table[SYS_PIPE] = Some(sys_pipe);
    table[SYS_READ] = Some(sys_read);
    table[SYS_KILL] = Some(sys_kill);
    table[SYS_EXEC] = Some(sys_exec);
    table[SYS_FSTAT] = Some(sys_fstat);
    table[SYS_CHDIR] = Some(sys_chdir);
    table[SYS_DUP] = Some(sys_dup);
    table[SYS_GETPID] = Some(sys_getpid);
    table[SYS_SBRK] = Some(sys_sbrk);
    table[SYS_PAUSE] = Some(sys_pause);
    table[SYS_UPTIME] = Some(sys_uptime);
    table[SYS_OPEN] = Some(sys_open);
    table[SYS_WRITE] = Some(sys_write);
    table[SYS_MKNOD] = Some(sys_mknod);
    table[SYS_UNLINK] = Some(sys_unlink);
    table[SYS_LINK] = Some(sys_link);
    table[SYS_MKDIR] = Some(sys_mkdir);
    table[SYS_CLOSE] = Some(sys_close);
    table[SYS_SYNC] = Some(sys_sync);
    table
};

/// Fetch an 8-byte pointer value from user memory.
pub(crate) fn fetchaddr(current: &mut CurrentProc, addr: UserAddr) -> KResult<UserAddr> {
    let sz = current.sz();
    addr.check_range(sz, 8)?;

    let mut bytes = [0u8; 8];
    current.copyin(addr, &mut bytes)?;
    Ok(UserAddr::new(u64::from_ne_bytes(bytes)))
}

fn argraw(current: &CurrentProc, n: usize) -> u64 {
    let tf = current.trapframe();

    match n {
        0 => tf.a0,
        1 => tf.a1,
        2 => tf.a2,
        3 => tf.a3,
        4 => tf.a4,
        5 => tf.a5,
        _ => panic!("argraw"),
    }
}

pub(crate) fn arg_i32(current: &CurrentProc, n: usize) -> c_int {
    argraw(current, n) as c_int
}

pub(crate) fn arg_addr(current: &CurrentProc, n: usize) -> UserAddr {
    UserAddr::new(argraw(current, n))
}

pub(crate) fn arg_str(current: &mut CurrentProc, n: usize, buf: &mut [u8]) -> KResult<()> {
    let addr = arg_addr(current, n);
    current.copyinstr(addr, buf)
}

pub(crate) fn syscall(current: &mut CurrentProc) {
    let num = current.trapframe().a7 as c_int;

    if num > 0 && (num as usize) < SYSCALLS.len() {
        if let Some(f) = SYSCALLS[num as usize] {
            current.trapframe_mut().a0 = match f(current) {
                Ok(value) => value,
                Err(e) => e.neg_code() as i64 as u64,
            };
            return;
        }
    }

    let name = current.name();
    kprintln!(
        "{} {}: unknown sys call {}",
        current.pid(),
        cstr_as_str(&name),
        num
    );
    current.trapframe_mut().a0 = Errno::NoSys.neg_code() as i64 as u64;
}
