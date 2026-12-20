//! Raw xv6 system calls plus a few string-friendly helpers.
//!
//! Syscalls return a non-negative value on success or a negative `-errno`
//! value on failure. The typed wrappers below keep that convention while
//! giving each syscall its natural return type (`i32`, a pointer, or `!`).
//! The raw `syscall` function and `SYS_*` numbers are crate-private
//! implementation details. Variants that take raw pointers are named `*_raw`
//! and are `unsafe`; variants taking `&str` (or pre-encoded `&[u8]`) are safe.

use crate::abi::{
    Errno, Stat, SBRK_EAGER, SBRK_LAZY, SYS_CHDIR, SYS_CLOSE, SYS_DUP, SYS_EXEC, SYS_EXIT,
    SYS_FORK, SYS_FSTAT, SYS_GETPID, SYS_KILL, SYS_LINK, SYS_MKDIR, SYS_MKNOD, SYS_OPEN, SYS_PAUSE,
    SYS_PIPE, SYS_READ, SYS_SBRK, SYS_SYNC, SYS_UNLINK, SYS_UPTIME, SYS_WAIT, SYS_WRITE,
};
use crate::{String, Vec};
use core::arch::asm;
use core::ptr;

#[inline(always)]
pub(crate) unsafe fn syscall(num: usize, a0: usize, a1: usize, a2: usize) -> isize {
    let ret: isize;
    asm!(
        "ecall",
        inlateout("a0") a0 => ret,
        in("a1") a1,
        in("a2") a2,
        in("a7") num,
        options(nostack)
    );
    ret
}

/// Issue a raw syscall with up to three register arguments.
///
/// # Safety
///
/// `num` must be a valid syscall number, and the arguments must satisfy that
/// syscall's ABI contract.
pub unsafe fn syscall_raw(num: usize, a0: usize, a1: usize, a2: usize) -> isize {
    // SAFETY: the caller upholds the raw syscall contract documented in this function's # Safety section.
    unsafe { syscall(num, a0, a1, a2) }
}

pub fn fork() -> i32 {
    // SAFETY: the xv6 ecall wrapper passes only scalar register arguments and performs no Rust memory access.
    unsafe { syscall(SYS_FORK, 0, 0, 0) as i32 }
}

pub fn exit(code: i32) -> ! {
    // SAFETY: the xv6 ecall wrapper passes only scalar register arguments and performs no Rust memory access.
    unsafe {
        syscall(SYS_EXIT, code as usize, 0, 0);
    }
    unreachable!()
}

/// Raw `wait(2)`: `status` must be null or a valid writable pointer.
///
/// # Safety
///
/// If `status` is non-null, it must be valid for writes of `i32`.
pub unsafe fn wait_raw(status: *mut i32) -> i32 {
    // SAFETY: the caller upholds the raw-pointer contract documented in this function's # Safety section.
    unsafe { syscall(SYS_WAIT, status as usize, 0, 0) as i32 }
}

pub fn wait(status: Option<&mut i32>) -> i32 {
    let p = match status {
        Some(s) => s as *mut i32,
        None => ptr::null_mut(),
    };
    // SAFETY: the borrowed slice/option reference is valid and exclusively or immutably borrowed for the syscall duration.
    unsafe { wait_raw(p) }
}

/// Raw `pipe(2)`: `fds` must point to two writable `i32`s.
///
/// # Safety
///
/// `fds` must be valid for writes of `[i32; 2]`.
pub unsafe fn pipe_raw(fds: *mut i32) -> i32 {
    // SAFETY: the caller upholds the raw-pointer contract documented in this function's # Safety section.
    unsafe { syscall(SYS_PIPE, fds as usize, 0, 0) as i32 }
}

pub fn pipe(fds: &mut [i32; 2]) -> i32 {
    // SAFETY: the borrowed slice/option reference is valid and exclusively or immutably borrowed for the syscall duration.
    unsafe { pipe_raw(fds.as_mut_ptr()) }
}

/// Raw `read(2)`.
///
/// # Safety
///
/// `buf` must be valid for writes of `n` bytes (unless intentionally testing
/// kernel fault handling with an invalid address).
pub unsafe fn sys_read(fd: i32, buf: *mut u8, n: usize) -> i32 {
    // SAFETY: the caller upholds the raw-pointer contract documented in this function's # Safety section.
    unsafe { syscall(SYS_READ, fd as usize, buf as usize, n) as i32 }
}

/// Raw `write(2)`.
///
/// # Safety
///
/// `buf` must be valid for reads of `n` bytes (unless intentionally testing
/// kernel fault handling with an invalid address).
pub unsafe fn sys_write(fd: i32, buf: *const u8, n: usize) -> i32 {
    // SAFETY: the caller upholds the raw-pointer contract documented in this function's # Safety section.
    unsafe { syscall(SYS_WRITE, fd as usize, buf as usize, n) as i32 }
}

pub fn read(fd: i32, buf: &mut [u8]) -> i32 {
    // SAFETY: the borrowed slice/option reference is valid and exclusively or immutably borrowed for the syscall duration.
    unsafe { sys_read(fd, buf.as_mut_ptr(), buf.len()) }
}

pub fn write(fd: i32, buf: &[u8]) -> i32 {
    // SAFETY: the borrowed slice/option reference is valid and exclusively or immutably borrowed for the syscall duration.
    unsafe { sys_write(fd, buf.as_ptr(), buf.len()) }
}

pub fn kill(pid: i32) -> i32 {
    // SAFETY: the xv6 ecall wrapper passes only scalar register arguments and performs no Rust memory access.
    unsafe { syscall(SYS_KILL, pid as usize, 0, 0) as i32 }
}

/// Raw `exec(2)`: both `path` and `argv` must be valid.
///
/// # Safety
///
/// `path` must point to a NUL-terminated string, and `argv` must point to a
/// null-terminated array of pointers to NUL-terminated strings.
pub unsafe fn exec_raw(path: *const u8, argv: *const *const u8) -> i32 {
    // SAFETY: the caller upholds the raw-pointer contract documented in this function's # Safety section.
    unsafe { syscall(SYS_EXEC, path as usize, argv as usize, 0) as i32 }
}

/// Raw `fstat(2)`: `st` must point to writable `Stat` storage.
///
/// # Safety
///
/// `st` must be valid for writes of `Stat`.
pub unsafe fn fstat_raw(fd: i32, st: *mut Stat) -> i32 {
    // SAFETY: the caller upholds the raw-pointer contract documented in this function's # Safety section.
    unsafe { syscall(SYS_FSTAT, fd as usize, st as usize, 0) as i32 }
}

pub fn fstat(fd: i32, st: &mut Stat) -> i32 {
    // SAFETY: the borrowed Stat reference remains valid for writes for the duration of the fstat syscall.
    unsafe { fstat_raw(fd, st) }
}

/// Raw `chdir(2)`: `path` must point to a NUL-terminated string.
///
/// # Safety
///
/// `path` must be a valid pointer to a NUL-terminated string.
pub unsafe fn chdir_raw(path: *const u8) -> i32 {
    // SAFETY: the caller upholds the raw-pointer contract documented in this function's # Safety section.
    unsafe { syscall(SYS_CHDIR, path as usize, 0, 0) as i32 }
}

pub fn dup(fd: i32) -> i32 {
    // SAFETY: the xv6 ecall wrapper passes only scalar register arguments and performs no Rust memory access.
    unsafe { syscall(SYS_DUP, fd as usize, 0, 0) as i32 }
}

pub fn getpid() -> i32 {
    // SAFETY: the xv6 ecall wrapper passes only scalar register arguments and performs no Rust memory access.
    unsafe { syscall(SYS_GETPID, 0, 0, 0) as i32 }
}

pub fn sys_sbrk(n: i32, t: i32) -> *mut u8 {
    // SAFETY: the xv6 ecall wrapper passes only scalar register arguments and performs no Rust memory access.
    unsafe { syscall(SYS_SBRK, n as isize as usize, t as usize, 0) as *mut u8 }
}

/// `sbrk` as used by xv6's ulib: eagerly grow/shrink the heap.
pub fn sbrk(n: i32) -> *mut u8 {
    sys_sbrk(n, SBRK_EAGER)
}

pub fn sbrklazy(n: i32) -> *mut u8 {
    sys_sbrk(n, SBRK_LAZY)
}

pub fn pause(n: i32) -> i32 {
    // SAFETY: the xv6 ecall wrapper passes only scalar register arguments and performs no Rust memory access.
    unsafe { syscall(SYS_PAUSE, n as usize, 0, 0) as i32 }
}

pub fn uptime() -> i32 {
    // SAFETY: the xv6 ecall wrapper passes only scalar register arguments and performs no Rust memory access.
    unsafe { syscall(SYS_UPTIME, 0, 0, 0) as i32 }
}

/// Raw `open(2)`: `path` must point to a NUL-terminated string.
///
/// # Safety
///
/// `path` must be a valid pointer to a NUL-terminated string.
pub unsafe fn open_raw(path: *const u8, flags: i32) -> i32 {
    // SAFETY: the caller upholds the raw-pointer contract documented in this function's # Safety section.
    unsafe { syscall(SYS_OPEN, path as usize, flags as usize, 0) as i32 }
}

/// Raw `mknod(2)`: `path` must point to a NUL-terminated string.
///
/// # Safety
///
/// `path` must be a valid pointer to a NUL-terminated string.
pub unsafe fn mknod_raw(path: *const u8, major: i32, minor: i32) -> i32 {
    // SAFETY: the caller upholds the raw-pointer contract documented in this function's # Safety section.
    unsafe {
        syscall(
            SYS_MKNOD,
            path as usize,
            major as isize as usize,
            minor as isize as usize,
        ) as i32
    }
}

/// Raw `unlink(2)`: `path` must point to a NUL-terminated string.
///
/// # Safety
///
/// `path` must be a valid pointer to a NUL-terminated string.
pub unsafe fn unlink_raw(path: *const u8) -> i32 {
    // SAFETY: the caller upholds the raw-pointer contract documented in this function's # Safety section.
    unsafe { syscall(SYS_UNLINK, path as usize, 0, 0) as i32 }
}

/// Raw `link(2)`: both paths must be NUL-terminated.
///
/// # Safety
///
/// `old` and `new` must be valid pointers to NUL-terminated strings.
pub unsafe fn link_raw(old: *const u8, new: *const u8) -> i32 {
    // SAFETY: the caller upholds the raw-pointer contract documented in this function's # Safety section.
    unsafe { syscall(SYS_LINK, old as usize, new as usize, 0) as i32 }
}

/// Raw `mkdir(2)`: `path` must point to a NUL-terminated string.
///
/// # Safety
///
/// `path` must be a valid pointer to a NUL-terminated string.
pub unsafe fn mkdir_raw(path: *const u8) -> i32 {
    // SAFETY: the caller upholds the raw-pointer contract documented in this function's # Safety section.
    unsafe { syscall(SYS_MKDIR, path as usize, 0, 0) as i32 }
}

pub fn close(fd: i32) -> i32 {
    // SAFETY: the xv6 ecall wrapper passes only scalar register arguments and performs no Rust memory access.
    unsafe { syscall(SYS_CLOSE, fd as usize, 0, 0) as i32 }
}

pub fn sync() -> i32 {
    // SAFETY: the xv6 ecall wrapper passes only scalar register arguments and performs no Rust memory access.
    unsafe { syscall(SYS_SYNC, 0, 0, 0) as i32 }
}

// ---------------------------------------------------------------------------
// String-friendly wrappers.  xv6 expects NUL-terminated paths, so these copy
// short paths onto a stack buffer (avoiding heap allocation) and fall back to
// a temporary `Vec` only for paths >= STACK_CSTR_LEN bytes.
// ---------------------------------------------------------------------------

const STACK_CSTR_LEN: usize = 128;

pub fn cstr(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

fn with_cstr<R>(s: &str, f: impl FnOnce(*const u8) -> R) -> R {
    let bytes = s.as_bytes();
    if bytes.len() < STACK_CSTR_LEN {
        let mut buf = [0u8; STACK_CSTR_LEN];
        buf[..bytes.len()].copy_from_slice(bytes);
        f(buf.as_ptr())
    } else {
        let v = cstr(s);
        f(v.as_ptr())
    }
}

pub fn open(path: &str, flags: i32) -> i32 {
    // SAFETY: the closure receives a NUL-terminated path buffer that remains live and valid for the syscall call.
    with_cstr(path, |p| unsafe { open_raw(p, flags) })
}

/// Open a NUL-terminated byte slice path. Returns `-EINVAL` if `path` contains no NUL.
pub fn open_bytes(path: &[u8], flags: i32) -> i32 {
    if !path.contains(&0) {
        return Errno::Inval.neg_code();
    }
    // SAFETY: the closure receives a NUL-terminated path buffer that remains live and valid for the syscall call.
    unsafe { open_raw(path.as_ptr(), flags) }
}

pub fn unlink(path: &str) -> i32 {
    // SAFETY: the closure receives a NUL-terminated path buffer that remains live and valid for the syscall call.
    with_cstr(path, |p| unsafe { unlink_raw(p) })
}

pub fn mkdir(path: &str) -> i32 {
    // SAFETY: the closure receives a NUL-terminated path buffer that remains live and valid for the syscall call.
    with_cstr(path, |p| unsafe { mkdir_raw(p) })
}

pub fn chdir(path: &str) -> i32 {
    // SAFETY: the closure receives a NUL-terminated path buffer that remains live and valid for the syscall call.
    with_cstr(path, |p| unsafe { chdir_raw(p) })
}

pub fn link(old: &str, new: &str) -> i32 {
    // SAFETY: the closure receives a NUL-terminated path buffer that remains live and valid for the syscall call.
    with_cstr(old, |o| with_cstr(new, |n| unsafe { link_raw(o, n) }))
}

pub fn mknod(path: &str, major: i32, minor: i32) -> i32 {
    // SAFETY: the closure receives a NUL-terminated path buffer that remains live and valid for the syscall call.
    with_cstr(path, |p| unsafe { mknod_raw(p, major, minor) })
}

pub fn stat(path: &str, st: &mut Stat) -> i32 {
    let fd = open(path, crate::O_RDONLY);
    if fd < 0 {
        return fd;
    }
    let r = fstat(fd, st);
    close(fd);
    r
}

/// Build the argv array and exec.  Returns only on failure.
pub fn exec(path: &str, args: &[&str]) -> i32 {
    let path = cstr(path);
    let cargs: Vec<Vec<u8>> = args.iter().map(|a| cstr(a)).collect();
    let mut ptrs: Vec<*const u8> = cargs.iter().map(|a| a.as_ptr()).collect();
    ptrs.push(ptr::null());
    // SAFETY: path and ptrs contain NUL-terminated buffers and a null-terminated pointer array that stay live across the call.
    unsafe { exec_raw(path.as_ptr(), ptrs.as_ptr()) }
}

/// Copy a C string into a Rust `String` (lossily, for debugging output).
///
/// # Safety
///
/// `p` must point to a NUL-terminated byte string.
pub unsafe fn cstr_to_string(p: *const u8) -> String {
    let mut n = 0usize;
    // SAFETY: the caller guarantees p points to a NUL-terminated byte string; the loop and slice stay within that string.
    unsafe {
        while ptr::read_volatile(p.add(n)) != 0 {
            n += 1;
        }
        let bytes = core::slice::from_raw_parts(p, n);
        String::from_utf8_lossy(bytes).into_owned()
    }
}
