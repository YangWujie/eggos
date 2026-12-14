//! System-call argument fetching and dispatch.

use core::ffi::c_int;

use crate::abi::{
    SYS_CHDIR, SYS_CLOSE, SYS_DUP, SYS_EXEC, SYS_EXIT, SYS_FORK, SYS_FSTAT, SYS_GETPID, SYS_KILL,
    SYS_LINK, SYS_MKDIR, SYS_MKNOD, SYS_OPEN, SYS_PAUSE, SYS_PIPE, SYS_READ, SYS_SBRK, SYS_SYNC,
    SYS_UNLINK, SYS_UPTIME, SYS_WAIT, SYS_WRITE,
};
use crate::error::{Errno, KResult};
use crate::kprintln;
use crate::mm::vm::{copyin, copyinstr};
use crate::proc::process::myproc;
use crate::string::cstr_as_str;

type SyscallFn = unsafe fn() -> KResult<u64>;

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

pub(crate) unsafe fn fetchaddr(addr: u64) -> KResult<u64> {
    let p = unsafe { myproc() };
    let sz = unsafe { (*p).sz };

    if addr >= sz || addr.checked_add(8).is_none_or(|end| end > sz) {
        return Err(Errno::Fault);
    }

    let mut value = 0u64;
    unsafe {
        copyin(
            (*p).pagetable,
            sz,
            &mut value as *mut u64 as *mut u8,
            addr,
            8,
        )?
    };
    Ok(value)
}

pub(crate) unsafe fn fetchstr(addr: u64, buf: *mut u8, max: usize) -> KResult<()> {
    let p = unsafe { myproc() };
    let sz = unsafe { (*p).sz };

    unsafe { copyinstr((*p).pagetable, sz, buf, addr, max as u64)? };
    Ok(())
}

unsafe fn argraw(n: usize) -> u64 {
    let p = unsafe { myproc() };
    let tf = unsafe { &*(*p).trapframe };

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

pub(crate) unsafe fn arg_i32(n: usize) -> c_int {
    unsafe { argraw(n) as c_int }
}

pub(crate) unsafe fn arg_addr(n: usize) -> u64 {
    unsafe { argraw(n) }
}

pub(crate) unsafe fn arg_str(n: usize, buf: &mut [u8]) -> KResult<()> {
    let addr = unsafe { arg_addr(n) };
    unsafe { fetchstr(addr, buf.as_mut_ptr(), buf.len()) }
}

pub(crate) unsafe fn syscall() {
    let p = unsafe { myproc() };
    let tf = unsafe { (*p).trapframe };
    let num = unsafe { (*tf).a7 } as c_int;

    if num > 0 && (num as usize) < SYSCALLS.len() {
        if let Some(f) = SYSCALLS[num as usize] {
            let value = unsafe { f() };
            unsafe { (*tf).a0 = value.unwrap_or(u64::MAX) };
            return;
        }
    }

    kprintln!(
        "{} {}: unknown sys call {}",
        unsafe { (*p).pid },
        cstr_as_str(unsafe { &(*p).name }),
        num
    );
    unsafe { (*tf).a0 = u64::MAX };
}
