//! Filesystem-related system calls.

use core::ffi::{c_char, c_int, c_void};
use core::ptr;

use crate::exec::kexec;
use crate::file::{
    filealloc, fileclose, filedup, fileread, filestat, filewrite, File, FD_DEVICE, FD_INODE,
};
use crate::fs::{
    dirlink, dirlookup, ialloc, ilock, iput, itrunc, iunlock, iunlockput, iupdate, namecmp, namei,
    nameiparent, readi, writei, Dirent, Inode,
};
use crate::kalloc::{kalloc, kfree};
use crate::log::{begin_op, end_op};
use crate::pipe::pipealloc;
use crate::printk::panic;
use crate::proc::myproc;
use crate::syscall::{argaddr, argint, argstr, fetchaddr, fetchstr};
use crate::vm::copyout;

const NOFILE: usize = 16;
const MAXPATH: usize = 128;
const DIRSIZ: usize = 14;
const MAXARG: usize = 32;
const PGSIZE: c_int = 4096;
const NDEV: c_int = 10;
const NLINK_MAX: i16 = 32767;

const T_DIR: i16 = 1;
const T_FILE: i16 = 2;
const T_DEVICE: i16 = 3;

const O_RDONLY: c_int = 0;
const O_WRONLY: c_int = 1;
const O_RDWR: c_int = 2;
const O_CREATE: c_int = 0x200;
const O_TRUNC: c_int = 0x400;

unsafe fn argfd(n: c_int, pfd: *mut c_int, pf: *mut *mut File) -> c_int {
    let mut fd = 0 as c_int;
    unsafe { argint(n, &mut fd) };

    if fd < 0 || fd as usize >= NOFILE {
        return -1;
    }

    let f = unsafe { *(*myproc()).ofile.get_unchecked(fd as usize) }.cast::<File>();
    if f.is_null() {
        return -1;
    }

    if !pfd.is_null() {
        unsafe { *pfd = fd };
    }
    if !pf.is_null() {
        unsafe { *pf = f };
    }
    0
}

unsafe fn fdalloc(f: *mut File) -> c_int {
    let p = unsafe { myproc() };
    let mut fd = 0usize;

    while fd < NOFILE {
        if unsafe { *(*p).ofile.get_unchecked(fd) }.is_null() {
            unsafe { *(*p).ofile.get_unchecked_mut(fd) = f.cast::<c_void>() };
            return fd as c_int;
        }
        fd += 1;
    }

    -1
}

#[no_mangle]
pub unsafe extern "C" fn sys_dup() -> u64 {
    let mut f: *mut File = ptr::null_mut();
    if unsafe { argfd(0, ptr::null_mut(), &mut f) } < 0 {
        return u64::MAX;
    }

    let fd = unsafe { fdalloc(f) };
    if fd < 0 {
        return u64::MAX;
    }

    unsafe { filedup(f) };
    fd as u64
}

#[no_mangle]
pub unsafe extern "C" fn sys_read() -> u64 {
    let mut p = 0u64;
    let mut n = 0 as c_int;
    unsafe {
        argaddr(1, &mut p);
        argint(2, &mut n);
    }

    let mut f: *mut File = ptr::null_mut();
    if unsafe { argfd(0, ptr::null_mut(), &mut f) } < 0 {
        return u64::MAX;
    }

    unsafe { fileread(f, p, n) as u64 }
}

#[no_mangle]
pub unsafe extern "C" fn sys_write() -> u64 {
    let mut p = 0u64;
    let mut n = 0 as c_int;
    unsafe {
        argaddr(1, &mut p);
        argint(2, &mut n);
    }

    let mut f: *mut File = ptr::null_mut();
    if unsafe { argfd(0, ptr::null_mut(), &mut f) } < 0 {
        return u64::MAX;
    }

    unsafe { filewrite(f, p, n) as u64 }
}

#[no_mangle]
pub unsafe extern "C" fn sys_close() -> u64 {
    let mut fd = 0 as c_int;
    let mut f: *mut File = ptr::null_mut();
    if unsafe { argfd(0, &mut fd, &mut f) } < 0 {
        return u64::MAX;
    }

    unsafe {
        *(*myproc()).ofile.get_unchecked_mut(fd as usize) = ptr::null_mut();
        fileclose(f);
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn sys_fstat() -> u64 {
    let mut st = 0u64;
    unsafe { argaddr(1, &mut st) };

    let mut f: *mut File = ptr::null_mut();
    if unsafe { argfd(0, ptr::null_mut(), &mut f) } < 0 {
        return u64::MAX;
    }

    unsafe { filestat(f, st) as u64 }
}

unsafe fn link_bad(ip: *mut Inode) -> u64 {
    unsafe {
        ilock(ip);
        (*ip).nlink -= 1;
        iupdate(ip);
        iunlockput(ip);
        end_op();
    }
    u64::MAX
}

#[no_mangle]
pub unsafe extern "C" fn sys_link() -> u64 {
    let mut old = [0u8; MAXPATH];
    let mut new = [0u8; MAXPATH];
    let mut name = [0u8; DIRSIZ];

    if unsafe { argstr(0, old.as_mut_ptr(), MAXPATH as c_int) } < 0
        || unsafe { argstr(1, new.as_mut_ptr(), MAXPATH as c_int) } < 0
    {
        return u64::MAX;
    }

    unsafe { begin_op() };
    let ip = unsafe { namei(old.as_ptr().cast::<c_char>()) };
    if ip.is_null() {
        unsafe { end_op() };
        return u64::MAX;
    }

    unsafe { ilock(ip) };
    if unsafe { (*ip).type_ } == T_DIR || unsafe { (*ip).nlink } >= NLINK_MAX {
        unsafe {
            iunlockput(ip);
            end_op();
        }
        return u64::MAX;
    }

    unsafe {
        (*ip).nlink += 1;
        iupdate(ip);
        iunlock(ip);
    }

    let dp = unsafe {
        nameiparent(
            new.as_ptr().cast::<c_char>(),
            name.as_mut_ptr().cast::<c_char>(),
        )
    };
    if dp.is_null() {
        return unsafe { link_bad(ip) };
    }

    unsafe { ilock(dp) };
    if unsafe { (*dp).nlink } == 0 {
        unsafe { iunlockput(dp) };
        return unsafe { link_bad(ip) };
    }
    if unsafe { (*dp).dev } != unsafe { (*ip).dev }
        || unsafe { dirlink(dp, name.as_ptr().cast::<c_char>(), (*ip).inum) } < 0
    {
        unsafe { iunlockput(dp) };
        return unsafe { link_bad(ip) };
    }

    unsafe {
        iunlockput(dp);
        iput(ip);
        end_op();
    }
    0
}

unsafe fn isdirempty_inode(dp: *mut Inode) -> c_int {
    let mut off = 2 * core::mem::size_of::<Dirent>() as u32;
    while off < unsafe { (*dp).size } {
        let mut de = Dirent::default();
        if unsafe {
            readi(
                dp,
                0,
                &mut de as *mut Dirent as u64,
                off,
                core::mem::size_of::<Dirent>() as u32,
            )
        } != core::mem::size_of::<Dirent>() as c_int
        {
            unsafe { panic(b"isdirempty: readi\0".as_ptr() as *const c_char) };
        }
        if de.inum != 0 {
            return 0;
        }
        off += core::mem::size_of::<Dirent>() as u32;
    }
    1
}

#[no_mangle]
pub unsafe extern "C" fn sys_unlink() -> u64 {
    let mut path = [0u8; MAXPATH];
    let mut name = [0u8; DIRSIZ];
    let mut de = Dirent::default();

    if unsafe { argstr(0, path.as_mut_ptr(), MAXPATH as c_int) } < 0 {
        return u64::MAX;
    }

    unsafe { begin_op() };
    let dp = unsafe {
        nameiparent(
            path.as_ptr().cast::<c_char>(),
            name.as_mut_ptr().cast::<c_char>(),
        )
    };
    if dp.is_null() {
        unsafe { end_op() };
        return u64::MAX;
    }

    unsafe { ilock(dp) };

    if unsafe {
        namecmp(
            name.as_ptr().cast::<c_char>(),
            b".\0".as_ptr().cast::<c_char>(),
        )
    } == 0
        || unsafe {
            namecmp(
                name.as_ptr().cast::<c_char>(),
                b"..\0".as_ptr().cast::<c_char>(),
            )
        } == 0
    {
        unsafe {
            iunlockput(dp);
            end_op();
        }
        return u64::MAX;
    }

    let mut off = 0u32;
    let ip = unsafe { dirlookup(dp, name.as_ptr().cast::<c_char>(), &mut off) };
    if ip.is_null() {
        unsafe {
            iunlockput(dp);
            end_op();
        }
        return u64::MAX;
    }

    unsafe { ilock(ip) };
    if unsafe { (*ip).nlink } < 1 {
        unsafe { panic(b"unlink: nlink < 1\0".as_ptr() as *const c_char) };
    }
    if unsafe { (*ip).type_ } == T_DIR && unsafe { isdirempty_inode(ip) } == 0 {
        unsafe {
            iunlockput(ip);
            iunlockput(dp);
            end_op();
        }
        return u64::MAX;
    }

    if unsafe {
        writei(
            dp,
            0,
            &mut de as *mut Dirent as u64,
            off,
            core::mem::size_of::<Dirent>() as u32,
        )
    } != core::mem::size_of::<Dirent>() as c_int
    {
        unsafe { panic(b"unlink: writei\0".as_ptr() as *const c_char) };
    }

    if unsafe { (*ip).type_ } == T_DIR {
        unsafe {
            (*dp).nlink -= 1;
            iupdate(dp);
        }
    }
    unsafe { iunlockput(dp) };

    unsafe {
        (*ip).nlink -= 1;
        iupdate(ip);
        iunlockput(ip);
        end_op();
    }
    0
}

unsafe fn create_fail(ip: *mut Inode, dp: *mut Inode) -> *mut Inode {
    unsafe {
        (*ip).nlink = 0;
        iupdate(ip);
        iunlockput(ip);
        iunlockput(dp);
    }
    ptr::null_mut()
}

unsafe fn create(path: *const c_char, type_: i16, major: i16, minor: i16) -> *mut Inode {
    let mut name = [0u8; DIRSIZ];
    let dp = unsafe { nameiparent(path, name.as_mut_ptr().cast::<c_char>()) };
    if dp.is_null() {
        return ptr::null_mut();
    }

    unsafe { ilock(dp) };
    if unsafe { (*dp).nlink } == 0 {
        unsafe { iunlockput(dp) };
        return ptr::null_mut();
    }
    if type_ == T_DIR && unsafe { (*dp).nlink } >= NLINK_MAX {
        unsafe { iunlockput(dp) };
        return ptr::null_mut();
    }

    let ip = unsafe { dirlookup(dp, name.as_ptr().cast::<c_char>(), ptr::null_mut()) };
    if !ip.is_null() {
        unsafe { iunlockput(dp) };
        unsafe { ilock(ip) };
        if type_ == T_FILE
            && (unsafe { (*ip).type_ } == T_FILE || unsafe { (*ip).type_ } == T_DEVICE)
        {
            return ip;
        }
        unsafe { iunlockput(ip) };
        return ptr::null_mut();
    }

    let ip = unsafe { ialloc((*dp).dev, type_) };
    if ip.is_null() {
        unsafe { iunlockput(dp) };
        return ptr::null_mut();
    }

    unsafe {
        ilock(ip);
        (*ip).major = major;
        (*ip).minor = minor;
        (*ip).nlink = 1;
        iupdate(ip);
    }

    if type_ == T_DIR {
        if unsafe { dirlink(ip, b".\0".as_ptr().cast::<c_char>(), (*ip).inum) } < 0
            || unsafe { dirlink(ip, b"..\0".as_ptr().cast::<c_char>(), (*dp).inum) } < 0
        {
            return unsafe { create_fail(ip, dp) };
        }
    }

    if unsafe { dirlink(dp, name.as_ptr().cast::<c_char>(), (*ip).inum) } < 0 {
        return unsafe { create_fail(ip, dp) };
    }

    if type_ == T_DIR {
        unsafe {
            (*dp).nlink += 1;
            iupdate(dp);
        }
    }

    unsafe { iunlockput(dp) };
    ip
}

#[no_mangle]
pub unsafe extern "C" fn sys_open() -> u64 {
    let mut path = [0u8; MAXPATH];
    let mut omode = 0 as c_int;

    unsafe { argint(1, &mut omode) };
    if unsafe { argstr(0, path.as_mut_ptr(), MAXPATH as c_int) } < 0 {
        return u64::MAX;
    }

    unsafe { begin_op() };

    let ip = if omode & O_CREATE != 0 {
        let ip = unsafe { create(path.as_ptr().cast::<c_char>(), T_FILE, 0, 0) };
        if ip.is_null() {
            unsafe { end_op() };
            return u64::MAX;
        }
        ip
    } else {
        let ip = unsafe { namei(path.as_ptr().cast::<c_char>()) };
        if ip.is_null() {
            unsafe { end_op() };
            return u64::MAX;
        }
        unsafe { ilock(ip) };
        if unsafe { (*ip).type_ } == T_DIR && omode != O_RDONLY {
            unsafe {
                iunlockput(ip);
                end_op();
            }
            return u64::MAX;
        }
        ip
    };

    if unsafe { (*ip).type_ } == T_DEVICE
        && (unsafe { (*ip).major } < 0 || unsafe { (*ip).major } as c_int >= NDEV)
    {
        unsafe {
            iunlockput(ip);
            end_op();
        }
        return u64::MAX;
    }

    let f = unsafe { filealloc() };
    if f.is_null() {
        unsafe {
            iunlockput(ip);
            end_op();
        }
        return u64::MAX;
    }

    let fd = unsafe { fdalloc(f) };
    if fd < 0 {
        unsafe {
            fileclose(f);
            iunlockput(ip);
            end_op();
        }
        return u64::MAX;
    }

    unsafe {
        if (*ip).type_ == T_DEVICE {
            (*f).type_ = FD_DEVICE;
            (*f).major = (*ip).major;
        } else {
            (*f).type_ = FD_INODE;
            (*f).off = 0;
        }
        (*f).ip = ip.cast::<c_void>();
        (*f).readable = (omode & O_WRONLY == 0) as c_char;
        (*f).writable = (omode & O_WRONLY != 0 || omode & O_RDWR != 0) as c_char;

        if omode & O_TRUNC != 0 && (*ip).type_ == T_FILE {
            itrunc(ip);
        }

        iunlock(ip);
        end_op();
    }

    fd as u64
}

#[no_mangle]
pub unsafe extern "C" fn sys_mkdir() -> u64 {
    let mut path = [0u8; MAXPATH];

    unsafe { begin_op() };
    if unsafe { argstr(0, path.as_mut_ptr(), MAXPATH as c_int) } < 0 {
        unsafe { end_op() };
        return u64::MAX;
    }

    let ip = unsafe { create(path.as_ptr().cast::<c_char>(), T_DIR, 0, 0) };
    if ip.is_null() {
        unsafe { end_op() };
        return u64::MAX;
    }

    unsafe {
        iunlockput(ip);
        end_op();
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn sys_mknod() -> u64 {
    let mut path = [0u8; MAXPATH];
    let mut major = 0 as c_int;
    let mut minor = 0 as c_int;

    unsafe { begin_op() };
    unsafe {
        argint(1, &mut major);
        argint(2, &mut minor);
    }

    if unsafe { argstr(0, path.as_mut_ptr(), MAXPATH as c_int) } < 0 {
        unsafe { end_op() };
        return u64::MAX;
    }

    let ip = unsafe {
        create(
            path.as_ptr().cast::<c_char>(),
            T_DEVICE,
            major as i16,
            minor as i16,
        )
    };
    if ip.is_null() {
        unsafe { end_op() };
        return u64::MAX;
    }

    unsafe {
        iunlockput(ip);
        end_op();
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn sys_chdir() -> u64 {
    let mut path = [0u8; MAXPATH];
    let p = unsafe { myproc() };

    unsafe { begin_op() };
    if unsafe { argstr(0, path.as_mut_ptr(), MAXPATH as c_int) } < 0 {
        unsafe { end_op() };
        return u64::MAX;
    }

    let ip = unsafe { namei(path.as_ptr().cast::<c_char>()) };
    if ip.is_null() {
        unsafe { end_op() };
        return u64::MAX;
    }

    unsafe { ilock(ip) };
    if unsafe { (*ip).type_ } != T_DIR {
        unsafe {
            iunlockput(ip);
            end_op();
        }
        return u64::MAX;
    }

    unsafe {
        iunlock(ip);
        iput((*p).cwd.cast::<Inode>());
        end_op();
        (*p).cwd = ip.cast::<c_void>();
    }
    0
}

unsafe fn free_argv(argv: &[*mut c_char; MAXARG]) {
    let mut i = 0usize;
    while i < MAXARG {
        let p = unsafe { *argv.get_unchecked(i) };
        if p.is_null() {
            break;
        }
        unsafe { kfree(p.cast::<c_void>()) };
        i += 1;
    }
}

#[no_mangle]
pub unsafe extern "C" fn sys_exec() -> u64 {
    let mut path = [0u8; MAXPATH];
    let mut uargv = 0u64;
    let mut argv: [*mut c_char; MAXARG] = [ptr::null_mut(); MAXARG];

    unsafe { argaddr(1, &mut uargv) };
    if unsafe { argstr(0, path.as_mut_ptr(), MAXPATH as c_int) } < 0 {
        return u64::MAX;
    }

    let mut i = 0usize;
    loop {
        if i >= MAXARG {
            unsafe { free_argv(&argv) };
            return u64::MAX;
        }

        let mut uarg = 0u64;
        if unsafe { fetchaddr(uargv.wrapping_add((i * 8) as u64), &mut uarg) } < 0 {
            unsafe { free_argv(&argv) };
            return u64::MAX;
        }

        if uarg == 0 {
            unsafe { *argv.get_unchecked_mut(i) = ptr::null_mut() };
            break;
        }

        let p = unsafe { kalloc() }.cast::<c_char>();
        if p.is_null() {
            unsafe { free_argv(&argv) };
            return u64::MAX;
        }
        unsafe { *argv.get_unchecked_mut(i) = p };

        if unsafe { fetchstr(uarg, p.cast::<u8>(), PGSIZE) } < 0 {
            unsafe { free_argv(&argv) };
            return u64::MAX;
        }

        i += 1;
    }

    let ret = unsafe {
        kexec(
            path.as_ptr().cast::<c_char>(),
            argv.as_ptr() as *const *const c_char,
        )
    };
    unsafe { free_argv(&argv) };
    ret as u64
}

#[no_mangle]
pub unsafe extern "C" fn sys_pipe() -> u64 {
    let mut fdarray = 0u64;
    let mut rf: *mut File = ptr::null_mut();
    let mut wf: *mut File = ptr::null_mut();
    let p = unsafe { myproc() };

    unsafe { argaddr(0, &mut fdarray) };

    if unsafe { pipealloc(&mut rf, &mut wf) } < 0 {
        return u64::MAX;
    }

    let fd0 = unsafe { fdalloc(rf) };
    if fd0 < 0 {
        unsafe {
            fileclose(rf);
            fileclose(wf);
        }
        return u64::MAX;
    }

    let fd1 = unsafe { fdalloc(wf) };
    if fd1 < 0 {
        unsafe {
            *(*p).ofile.get_unchecked_mut(fd0 as usize) = ptr::null_mut();
            fileclose(rf);
            fileclose(wf);
        }
        return u64::MAX;
    }

    if unsafe {
        copyout(
            (*p).pagetable,
            (*p).sz,
            fdarray,
            &fd0 as *const c_int as *const u8,
            4,
        )
    } < 0
        || unsafe {
            copyout(
                (*p).pagetable,
                (*p).sz,
                fdarray.wrapping_add(4),
                &fd1 as *const c_int as *const u8,
                4,
            )
        } < 0
    {
        unsafe {
            *(*p).ofile.get_unchecked_mut(fd0 as usize) = ptr::null_mut();
            *(*p).ofile.get_unchecked_mut(fd1 as usize) = ptr::null_mut();
            fileclose(rf);
            fileclose(wf);
        }
        return u64::MAX;
    }

    0
}
