//! System-call argument fetching and dispatch.

use core::ffi::{c_char, c_int};
use core::ptr;

use crate::printk::{panic, printk};
use crate::proc::myproc;
use crate::string::c_str_len_raw;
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

type SyscallFn = unsafe extern "C" fn() -> u64;

extern "C" {
    fn sys_fork() -> u64;
    fn sys_exit() -> u64;
    fn sys_wait() -> u64;
    fn sys_pipe() -> u64;
    fn sys_read() -> u64;
    fn sys_kill() -> u64;
    fn sys_exec() -> u64;
    fn sys_fstat() -> u64;
    fn sys_chdir() -> u64;
    fn sys_dup() -> u64;
    fn sys_getpid() -> u64;
    fn sys_sbrk() -> u64;
    fn sys_pause() -> u64;
    fn sys_uptime() -> u64;
    fn sys_open() -> u64;
    fn sys_write() -> u64;
    fn sys_mknod() -> u64;
    fn sys_unlink() -> u64;
    fn sys_link() -> u64;
    fn sys_mkdir() -> u64;
    fn sys_close() -> u64;
    fn sys_sync() -> u64;
}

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

#[no_mangle]
pub unsafe extern "C" fn fetchaddr(addr: u64, ip: *mut u64) -> c_int {
    let p = unsafe { myproc() };
    let sz = unsafe { (*p).sz };

    if addr >= sz || addr.checked_add(8).is_none_or(|end| end > sz) {
        return -1;
    }

    if unsafe { copyin((*p).pagetable, sz, ip.cast::<u8>(), addr, 8) } != 0 {
        return -1;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn fetchstr(addr: u64, buf: *mut u8, max: c_int) -> c_int {
    let p = unsafe { myproc() };
    let sz = unsafe { (*p).sz };

    if unsafe { copyinstr((*p).pagetable, sz, buf, addr, max as u64) } < 0 {
        return -1;
    }

    unsafe { c_str_len_raw(buf) as c_int }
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
        _ => unsafe { panic(b"argraw\0".as_ptr() as *const c_char) },
    }
}

#[no_mangle]
pub unsafe extern "C" fn argint(n: c_int, ip: *mut c_int) {
    unsafe { ptr::write(ip, argraw(n) as c_int) };
}

#[no_mangle]
pub unsafe extern "C" fn argaddr(n: c_int, ip: *mut u64) {
    unsafe { ptr::write(ip, argraw(n)) };
}

#[no_mangle]
pub unsafe extern "C" fn argstr(n: c_int, buf: *mut u8, max: c_int) -> c_int {
    let mut addr = 0u64;
    unsafe { argaddr(n, &mut addr) };
    unsafe { fetchstr(addr, buf, max) }
}

#[no_mangle]
pub unsafe extern "C" fn syscall() {
    let p = unsafe { myproc() };
    let tf = unsafe { (*p).trapframe };
    let num = unsafe { (*tf).regs[A7_INDEX] } as c_int;

    if num > 0 && (num as usize) < SYSCALLS.len() {
        if let Some(f) = SYSCALLS[num as usize] {
            unsafe { (*tf).regs[A0_INDEX] = f() };
            return;
        }
    }

    unsafe {
        printk(
            b"%d %s: unknown sys call %d\n\0".as_ptr(),
            (*p).pid,
            (*p).name.as_ptr() as *const c_char,
            num,
        );
        (*tf).regs[A0_INDEX] = u64::MAX;
    }
}
