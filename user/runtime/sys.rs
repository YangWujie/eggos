//! Raw xv6 system calls plus a few string-friendly helpers.
//!
//! xv6 syscalls return `-1` on failure unless documented otherwise. The typed
//! wrappers below keep that convention while giving each syscall its natural
//! return type (`i32`, a pointer, or `!`). The raw `syscall` function and
//! `SYS_*` numbers are crate-private implementation details.  Variants that
//! take raw pointers are named `*_raw` and are `unsafe`; variants taking
//! `&str` (or pre-encoded `&[u8]`) are safe.

use crate::ulib::Stat;
use crate::{String, Vec};
use core::arch::asm;
use core::ptr;

pub(crate) const SYS_FORK: usize = 1;
pub(crate) const SYS_EXIT: usize = 2;
pub(crate) const SYS_WAIT: usize = 3;
pub(crate) const SYS_PIPE: usize = 4;
pub(crate) const SYS_READ: usize = 5;
pub(crate) const SYS_KILL: usize = 6;
pub(crate) const SYS_EXEC: usize = 7;
pub(crate) const SYS_FSTAT: usize = 8;
pub(crate) const SYS_CHDIR: usize = 9;
pub(crate) const SYS_DUP: usize = 10;
pub(crate) const SYS_GETPID: usize = 11;
pub(crate) const SYS_SBRK: usize = 12;
pub(crate) const SYS_PAUSE: usize = 13;
pub(crate) const SYS_UPTIME: usize = 14;
pub(crate) const SYS_OPEN: usize = 15;
pub(crate) const SYS_WRITE: usize = 16;
pub(crate) const SYS_MKNOD: usize = 17;
pub(crate) const SYS_UNLINK: usize = 18;
pub(crate) const SYS_LINK: usize = 19;
pub(crate) const SYS_MKDIR: usize = 20;
pub(crate) const SYS_CLOSE: usize = 21;
pub(crate) const SYS_SYNC: usize = 22;

pub(crate) const SBRK_EAGER: i32 = 1;
pub(crate) const SBRK_LAZY: i32 = 2;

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

pub fn fork() -> i32 {
    unsafe { syscall(SYS_FORK, 0, 0, 0) as i32 }
}

pub fn exit(code: i32) -> ! {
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
    unsafe { syscall(SYS_WAIT, status as usize, 0, 0) as i32 }
}

pub fn wait(status: Option<&mut i32>) -> i32 {
    let p = match status {
        Some(s) => s as *mut i32,
        None => ptr::null_mut(),
    };
    unsafe { wait_raw(p) }
}

/// Raw `pipe(2)`: `fds` must point to two writable `i32`s.
///
/// # Safety
///
/// `fds` must be valid for writes of `[i32; 2]`.
pub unsafe fn pipe_raw(fds: *mut i32) -> i32 {
    unsafe { syscall(SYS_PIPE, fds as usize, 0, 0) as i32 }
}

pub fn pipe(fds: &mut [i32; 2]) -> i32 {
    unsafe { pipe_raw(fds.as_mut_ptr()) }
}

/// Raw `read(2)`.
///
/// # Safety
///
/// `buf` must be valid for writes of `n` bytes (unless intentionally testing
/// kernel fault handling with an invalid address).
pub unsafe fn sys_read(fd: i32, buf: *mut u8, n: usize) -> i32 {
    unsafe { syscall(SYS_READ, fd as usize, buf as usize, n) as i32 }
}

/// Raw `write(2)`.
///
/// # Safety
///
/// `buf` must be valid for reads of `n` bytes (unless intentionally testing
/// kernel fault handling with an invalid address).
pub unsafe fn sys_write(fd: i32, buf: *const u8, n: usize) -> i32 {
    unsafe { syscall(SYS_WRITE, fd as usize, buf as usize, n) as i32 }
}

pub fn read(fd: i32, buf: &mut [u8]) -> i32 {
    unsafe { sys_read(fd, buf.as_mut_ptr(), buf.len()) }
}

pub fn write(fd: i32, buf: &[u8]) -> i32 {
    unsafe { sys_write(fd, buf.as_ptr(), buf.len()) }
}

pub fn kill(pid: i32) -> i32 {
    unsafe { syscall(SYS_KILL, pid as usize, 0, 0) as i32 }
}

/// Raw `exec(2)`: both `path` and `argv` must be valid.
///
/// # Safety
///
/// `path` must point to a NUL-terminated string, and `argv` must point to a
/// null-terminated array of pointers to NUL-terminated strings.
pub unsafe fn exec_raw(path: *const u8, argv: *const *const u8) -> i32 {
    unsafe { syscall(SYS_EXEC, path as usize, argv as usize, 0) as i32 }
}

pub fn fstat(fd: i32, st: &mut Stat) -> i32 {
    unsafe { syscall(SYS_FSTAT, fd as usize, st as *mut Stat as usize, 0) as i32 }
}

/// Raw `chdir(2)`: `path` must point to a NUL-terminated string.
///
/// # Safety
///
/// `path` must be a valid pointer to a NUL-terminated string.
pub unsafe fn chdir_raw(path: *const u8) -> i32 {
    unsafe { syscall(SYS_CHDIR, path as usize, 0, 0) as i32 }
}

pub fn dup(fd: i32) -> i32 {
    unsafe { syscall(SYS_DUP, fd as usize, 0, 0) as i32 }
}

pub fn getpid() -> i32 {
    unsafe { syscall(SYS_GETPID, 0, 0, 0) as i32 }
}

pub fn sys_sbrk(n: i32, t: i32) -> *mut u8 {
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
    unsafe { syscall(SYS_PAUSE, n as usize, 0, 0) as i32 }
}

pub fn uptime() -> i32 {
    unsafe { syscall(SYS_UPTIME, 0, 0, 0) as i32 }
}

/// Raw `open(2)`: `path` must point to a NUL-terminated string.
///
/// # Safety
///
/// `path` must be a valid pointer to a NUL-terminated string.
pub unsafe fn open_raw(path: *const u8, flags: i32) -> i32 {
    unsafe { syscall(SYS_OPEN, path as usize, flags as usize, 0) as i32 }
}

/// Raw `mknod(2)`: `path` must point to a NUL-terminated string.
///
/// # Safety
///
/// `path` must be a valid pointer to a NUL-terminated string.
pub unsafe fn mknod_raw(path: *const u8, major: i32, minor: i32) -> i32 {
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
    unsafe { syscall(SYS_UNLINK, path as usize, 0, 0) as i32 }
}

/// Raw `link(2)`: both paths must be NUL-terminated.
///
/// # Safety
///
/// `old` and `new` must be valid pointers to NUL-terminated strings.
pub unsafe fn link_raw(old: *const u8, new: *const u8) -> i32 {
    unsafe { syscall(SYS_LINK, old as usize, new as usize, 0) as i32 }
}

/// Raw `mkdir(2)`: `path` must point to a NUL-terminated string.
///
/// # Safety
///
/// `path` must be a valid pointer to a NUL-terminated string.
pub unsafe fn mkdir_raw(path: *const u8) -> i32 {
    unsafe { syscall(SYS_MKDIR, path as usize, 0, 0) as i32 }
}

pub fn close(fd: i32) -> i32 {
    unsafe { syscall(SYS_CLOSE, fd as usize, 0, 0) as i32 }
}

pub fn sync() -> i32 {
    unsafe { syscall(SYS_SYNC, 0, 0, 0) as i32 }
}

// ---------------------------------------------------------------------------
// String-friendly wrappers.  xv6 expects NUL-terminated paths, so these
// allocate a temporary C string for the duration of the call.
// ---------------------------------------------------------------------------

pub fn cstr(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

pub fn open(path: &str, flags: i32) -> i32 {
    unsafe { open_raw(cstr(path).as_ptr(), flags) }
}

/// Open a NUL-terminated byte slice path. Returns `-1` if `path` contains no NUL.
pub fn open_bytes(path: &[u8], flags: i32) -> i32 {
    if !path.contains(&0) {
        return -1;
    }
    unsafe { open_raw(path.as_ptr(), flags) }
}

pub fn unlink(path: &str) -> i32 {
    unsafe { unlink_raw(cstr(path).as_ptr()) }
}

pub fn mkdir(path: &str) -> i32 {
    unsafe { mkdir_raw(cstr(path).as_ptr()) }
}

pub fn chdir(path: &str) -> i32 {
    unsafe { chdir_raw(cstr(path).as_ptr()) }
}

pub fn link(old: &str, new: &str) -> i32 {
    unsafe { link_raw(cstr(old).as_ptr(), cstr(new).as_ptr()) }
}

pub fn mknod(path: &str, major: i32, minor: i32) -> i32 {
    unsafe { mknod_raw(cstr(path).as_ptr(), major, minor) }
}

pub fn stat(path: &str, st: &mut Stat) -> i32 {
    let fd = open(path, crate::O_RDONLY);
    if fd < 0 {
        return -1;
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
    unsafe { exec_raw(path.as_ptr(), ptrs.as_ptr()) }
}

/// Copy a C string into a Rust `String` (lossily, for debugging output).
///
/// # Safety
///
/// `p` must point to a NUL-terminated byte string.
pub unsafe fn cstr_to_string(p: *const u8) -> String {
    let mut n = 0usize;
    unsafe {
        while ptr::read_volatile(p.add(n)) != 0 {
            n += 1;
        }
        let bytes = core::slice::from_raw_parts(p, n);
        String::from_utf8_lossy(bytes).into_owned()
    }
}
