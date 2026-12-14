//! System-call argument fetching and dispatch.

use core::ffi::{c_char, c_int};
use core::ptr;

use crate::error::{Errno, KResult};
use crate::printk::{panic, printk};
use crate::proc::myproc;
use crate::vm::{copyin, copyinstr};

const A0_INDEX: usize = 9;
const A7_INDEX: usize = 16;

const SYS_FORK: usize = 1;
const SYS_EXIT: usize = 2;
const SYS_WAIT: usize = 3;
const SYS_PIPE: usize = 4;
const SYS_READ: usize = 5;
const SYS_KILL: usize = 6;
const SYS_EXEC: usize = 7;
const SYS_FSTAT: usize = 8;
const SYS_CHDIR: usize = 9;
const SYS_DUP: usize = 10;
const SYS_GETPID: usize = 11;
const SYS_SBRK: usize = 12;
const SYS_PAUSE: usize = 13;
const SYS_UPTIME: usize = 14;
const SYS_OPEN: usize = 15;
const SYS_WRITE: usize = 16;
const SYS_MKNOD: usize = 17;
const SYS_UNLINK: usize = 18;
const SYS_LINK: usize = 19;
const SYS_MKDIR: usize = 20;
const SYS_CLOSE: usize = 21;
const SYS_SYNC: usize = 22;

type SyscallFn = unsafe fn() -> KResult<u64>;

use crate::log::sys_sync;
use crate::sysfile::{
    sys_chdir, sys_close, sys_dup, sys_exec, sys_fstat, sys_link, sys_mkdir, sys_mknod, sys_open,
    sys_pipe, sys_read, sys_unlink, sys_write,
};
use crate::sysproc::{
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
    if unsafe {
        copyin(
            (*p).pagetable,
            sz,
            &mut value as *mut u64 as *mut u8,
            addr,
            8,
        )
    } != 0
    {
        return Err(Errno::Fault);
    }
    Ok(value)
}

pub(crate) unsafe fn fetchstr(addr: u64, buf: *mut u8, max: c_int) -> KResult<()> {
    let p = unsafe { myproc() };
    let sz = unsafe { (*p).sz };

    if unsafe { copyinstr((*p).pagetable, sz, buf, addr, max as u64) } < 0 {
        return Err(Errno::Fault);
    }

    Ok(())
}

unsafe fn argraw(n: c_int) -> u64 {
    let p = unsafe { myproc() };
    let tf = unsafe { (*p).trapframe };

    match n {
        0 => unsafe { (*tf).regs[A0_INDEX] },
        1 => unsafe { (*tf).regs[A0_INDEX + 1] },
        2 => unsafe { (*tf).regs[A0_INDEX + 2] },
        3 => unsafe { (*tf).regs[A0_INDEX + 3] },
        4 => unsafe { (*tf).regs[A0_INDEX + 4] },
        5 => unsafe { (*tf).regs[A0_INDEX + 5] },
        _ => unsafe { panic(c"argraw".as_ptr()) },
    }
}

pub(crate) unsafe fn argint(n: c_int, ip: *mut c_int) {
    unsafe { ptr::write(ip, argraw(n) as c_int) };
}

pub(crate) unsafe fn argaddr(n: c_int, ip: *mut u64) {
    unsafe { ptr::write(ip, argraw(n)) };
}

pub(crate) unsafe fn argstr(n: c_int, buf: *mut u8, max: c_int) -> KResult<()> {
    let mut addr = 0u64;
    unsafe { argaddr(n, &mut addr) };
    unsafe { fetchstr(addr, buf, max) }
}

pub(crate) unsafe fn syscall() {
    let p = unsafe { myproc() };
    let tf = unsafe { (*p).trapframe };
    let num = unsafe { (*tf).regs[A7_INDEX] } as c_int;

    if num > 0 && (num as usize) < SYSCALLS.len() {
        if let Some(f) = SYSCALLS[num as usize] {
            let value = unsafe { f() };
            unsafe { (*tf).regs[A0_INDEX] = value.unwrap_or(u64::MAX) };
            return;
        }
    }

    unsafe {
        printk(
            c"%d %s: unknown sys call %d\n".as_ptr(),
            (*p).pid,
            (*p).name.as_ptr() as *const c_char,
            num,
        );
        (*tf).regs[A0_INDEX] = u64::MAX;
    }
}
