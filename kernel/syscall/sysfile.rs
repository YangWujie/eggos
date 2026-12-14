//! Filesystem-related system calls.

use core::ffi::{c_char, c_int, c_void};
use core::ptr;

use crate::abi::{O_CREATE, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY};
use crate::arch::riscv::PGSIZE as PGSIZE_U64;
use crate::error::{Errno, KResult};
use crate::fs::file::{
    filealloc, fileclose, filedup, fileread, filestat, filewrite, File, FileKind,
};
use crate::fs::log::Txn;
use crate::fs::pipe::pipealloc;
use crate::fs::vfs::{
    dirlink, dirlookup, ialloc, iput, itrunc, iupdate, namecmp, namei, nameiparent, readi, writei,
    Inode, InodeRef,
};
use crate::fs_layout::{Dirent, DIRSIZ, T_DEVICE, T_DIR, T_FILE};
use crate::mm::kalloc::{kalloc, kfree};
use crate::mm::vm::copyout;
use crate::param::{MAXARG, MAXPATH, NDEV, NLINK_MAX, NOFILE};
use crate::proc::exec::load;
use crate::proc::process::myproc;
use crate::syscall::dispatch::{arg_addr, arg_i32, arg_str, fetchaddr, fetchstr};

const PGSIZE: usize = PGSIZE_U64 as usize;

unsafe fn argfd(n: usize) -> Option<(c_int, *mut File)> {
    let fd = unsafe { arg_i32(n) };

    if fd < 0 || fd as usize >= NOFILE {
        return None;
    }

    let f = unsafe { (*myproc()).ofile[fd as usize] };
    if f.is_null() {
        return None;
    }

    Some((fd, f))
}

unsafe fn fdalloc(f: *mut File) -> Option<c_int> {
    let p = unsafe { myproc() };
    let mut fd = 0usize;

    while fd < NOFILE {
        if unsafe { (*p).ofile[fd] }.is_null() {
            unsafe { (*p).ofile[fd] = f };
            return Some(fd as c_int);
        }
        fd += 1;
    }

    None
}

pub(crate) unsafe fn sys_dup() -> KResult<u64> {
    let Some((_, f)) = (unsafe { argfd(0) }) else {
        return Err(Errno::BadFd);
    };

    let Some(fd) = (unsafe { fdalloc(f) }) else {
        return Err(Errno::Fault);
    };

    unsafe { filedup(f) };
    Ok(fd as u64)
}

pub(crate) unsafe fn sys_read() -> KResult<u64> {
    let p = unsafe { arg_addr(1) };
    let n = unsafe { arg_i32(2) };

    let Some((_, f)) = (unsafe { argfd(0) }) else {
        return Err(Errno::BadFd);
    };

    Ok(unsafe { fileread(f, p, n)? } as u64)
}

pub(crate) unsafe fn sys_write() -> KResult<u64> {
    let p = unsafe { arg_addr(1) };
    let n = unsafe { arg_i32(2) };

    let Some((_, f)) = (unsafe { argfd(0) }) else {
        return Err(Errno::BadFd);
    };

    Ok(unsafe { filewrite(f, p, n)? } as u64)
}

pub(crate) unsafe fn sys_close() -> KResult<u64> {
    let Some((fd, f)) = (unsafe { argfd(0) }) else {
        return Err(Errno::BadFd);
    };

    unsafe {
        (*myproc()).ofile[fd as usize] = ptr::null_mut();
        fileclose(f);
    }
    Ok(0)
}

pub(crate) unsafe fn sys_fstat() -> KResult<u64> {
    let st = unsafe { arg_addr(1) };

    let Some((_, f)) = (unsafe { argfd(0) }) else {
        return Err(Errno::BadFd);
    };

    unsafe { filestat(f, st)? };
    Ok(0)
}

fn rollback_link(ip: &InodeRef) -> KResult<u64> {
    let _ilock = ip.lock();
    unsafe {
        (*ip.as_ptr()).nlink -= 1;
        iupdate(ip.as_ptr());
    }
    Err(Errno::Fault)
}

pub(crate) unsafe fn sys_link() -> KResult<u64> {
    let mut old = [0u8; MAXPATH];
    let mut new = [0u8; MAXPATH];
    let mut name = [0u8; DIRSIZ];

    unsafe {
        arg_str(0, &mut old)?;
        arg_str(1, &mut new)?;
    }

    let _txn = Txn::begin();
    let ip = unsafe { namei(old.as_ptr().cast::<c_char>()) }.ok_or(Errno::Fault)?;

    {
        let _ilock = ip.lock();
        if unsafe { (*ip.as_ptr()).kind } == T_DIR || unsafe { (*ip.as_ptr()).nlink } == NLINK_MAX {
            return Err(Errno::Fault);
        }

        unsafe {
            (*ip.as_ptr()).nlink += 1;
            iupdate(ip.as_ptr());
        }
    }

    let Some(dp) = (unsafe {
        nameiparent(
            new.as_ptr().cast::<c_char>(),
            name.as_mut_ptr().cast::<c_char>(),
        )
    }) else {
        return rollback_link(&ip);
    };

    {
        let _dlock = dp.lock();
        if unsafe { (*dp.as_ptr()).nlink } == 0
            || unsafe { (*dp.as_ptr()).dev } != unsafe { (*ip.as_ptr()).dev }
            || unsafe {
                dirlink(
                    dp.as_ptr(),
                    name.as_ptr().cast::<c_char>(),
                    (*ip.as_ptr()).inum,
                )
            }
            .is_err()
        {
            drop(_dlock);
            drop(dp);
            return rollback_link(&ip);
        }
    }

    Ok(0)
}

unsafe fn isdirempty_inode(dp: *mut Inode) -> bool {
    let mut off = 2 * core::mem::size_of::<Dirent>() as u32;
    while off < unsafe { (*dp).size } {
        let mut de = Dirent::default();
        if unsafe {
            readi(
                dp,
                false,
                &mut de as *mut Dirent as u64,
                off,
                core::mem::size_of::<Dirent>() as u32,
            )
        } != Ok(core::mem::size_of::<Dirent>() as u32)
        {
            panic!("isdirempty: readi");
        }
        if de.inum != 0 {
            return false;
        }
        off += core::mem::size_of::<Dirent>() as u32;
    }
    true
}

pub(crate) unsafe fn sys_unlink() -> KResult<u64> {
    let mut path = [0u8; MAXPATH];
    let mut name = [0u8; DIRSIZ];
    let mut de = Dirent::default();

    unsafe { arg_str(0, &mut path)? };

    let _txn = Txn::begin();
    let dp = unsafe {
        nameiparent(
            path.as_ptr().cast::<c_char>(),
            name.as_mut_ptr().cast::<c_char>(),
        )
    }
    .ok_or(Errno::Fault)?;

    let dlock = dp.lock();

    if unsafe { namecmp(name.as_ptr().cast::<c_char>(), c".".as_ptr()) }.is_eq()
        || unsafe { namecmp(name.as_ptr().cast::<c_char>(), c"..".as_ptr()) }.is_eq()
    {
        return Err(Errno::Fault);
    }

    let mut off = 0u32;
    let ip = unsafe { dirlookup(dp.as_ptr(), name.as_ptr().cast::<c_char>(), &mut off) }
        .ok_or(Errno::Fault)?;

    let _ilock = ip.lock();
    if unsafe { (*ip.as_ptr()).nlink } < 1 {
        panic!("unlink: nlink < 1");
    }
    if unsafe { (*ip.as_ptr()).kind } == T_DIR && !unsafe { isdirempty_inode(ip.as_ptr()) } {
        return Err(Errno::Fault);
    }

    if unsafe {
        writei(
            dp.as_ptr(),
            false,
            &mut de as *mut Dirent as u64,
            off,
            core::mem::size_of::<Dirent>() as u32,
        )
    } != Ok(core::mem::size_of::<Dirent>() as u32)
    {
        panic!("unlink: writei");
    }

    if unsafe { (*ip.as_ptr()).kind } == T_DIR {
        unsafe {
            (*dp.as_ptr()).nlink -= 1;
            iupdate(dp.as_ptr());
        }
    }
    drop(dlock);
    drop(dp);

    unsafe {
        (*ip.as_ptr()).nlink -= 1;
        iupdate(ip.as_ptr());
    }
    Ok(0)
}

unsafe fn create(path: *const c_char, kind: i16, major: i16, minor: i16) -> Option<InodeRef> {
    let mut name = [0u8; DIRSIZ];
    let dp = unsafe { nameiparent(path, name.as_mut_ptr().cast::<c_char>()) }?;

    let dlock = dp.lock();
    if unsafe { (*dp.as_ptr()).nlink } == 0 {
        return None;
    }
    if kind == T_DIR && unsafe { (*dp.as_ptr()).nlink } == NLINK_MAX {
        return None;
    }

    if let Some(ip) =
        unsafe { dirlookup(dp.as_ptr(), name.as_ptr().cast::<c_char>(), ptr::null_mut()) }
    {
        drop(dlock);
        drop(dp);
        let ilock = ip.lock();
        let existing_kind = unsafe { (*ip.as_ptr()).kind };
        drop(ilock);
        if kind == T_FILE && (existing_kind == T_FILE || existing_kind == T_DEVICE) {
            return Some(ip);
        }
        return None;
    }

    let ip = unsafe { ialloc((*dp.as_ptr()).dev, kind) }?;
    let ilock = ip.lock();
    unsafe {
        (*ip.as_ptr()).major = major;
        (*ip.as_ptr()).minor = minor;
        (*ip.as_ptr()).nlink = 1;
        iupdate(ip.as_ptr());
    }

    if kind == T_DIR
        && (unsafe { dirlink(ip.as_ptr(), c".".as_ptr(), (*ip.as_ptr()).inum) }.is_err()
            || unsafe { dirlink(ip.as_ptr(), c"..".as_ptr(), (*dp.as_ptr()).inum) }.is_err())
    {
        unsafe {
            (*ip.as_ptr()).nlink = 0;
            iupdate(ip.as_ptr());
        }
        return None;
    }

    if unsafe {
        dirlink(
            dp.as_ptr(),
            name.as_ptr().cast::<c_char>(),
            (*ip.as_ptr()).inum,
        )
    }
    .is_err()
    {
        unsafe {
            (*ip.as_ptr()).nlink = 0;
            iupdate(ip.as_ptr());
        }
        return None;
    }

    if kind == T_DIR {
        unsafe {
            (*dp.as_ptr()).nlink += 1;
            iupdate(dp.as_ptr());
        }
    }

    drop(ilock);
    drop(dlock);
    drop(dp);
    Some(ip)
}

pub(crate) unsafe fn sys_open() -> KResult<u64> {
    let mut path = [0u8; MAXPATH];
    let omode = unsafe { arg_i32(1) };
    unsafe { arg_str(0, &mut path)? };

    let _txn = Txn::begin();

    let ip = if omode & O_CREATE != 0 {
        unsafe { create(path.as_ptr().cast::<c_char>(), T_FILE, 0, 0) }.ok_or(Errno::Fault)?
    } else {
        unsafe { namei(path.as_ptr().cast::<c_char>()) }.ok_or(Errno::Fault)?
    };

    let ilock = ip.lock();
    if omode & O_CREATE == 0 && unsafe { (*ip.as_ptr()).kind } == T_DIR && omode != O_RDONLY {
        return Err(Errno::Fault);
    }

    if unsafe { (*ip.as_ptr()).kind } == T_DEVICE
        && (unsafe { (*ip.as_ptr()).major } < 0 || unsafe { (*ip.as_ptr()).major } as usize >= NDEV)
    {
        return Err(Errno::Fault);
    }

    let Some(f) = (unsafe { filealloc() }) else {
        return Err(Errno::NoMem);
    };
    let f = f.as_ptr();

    let Some(fd) = (unsafe { fdalloc(f) }) else {
        unsafe { fileclose(f) };
        return Err(Errno::Fault);
    };

    unsafe {
        (*f).kind = if (*ip.as_ptr()).kind == T_DEVICE {
            FileKind::Device {
                ip: ip.as_ptr(),
                major: (*ip.as_ptr()).major,
            }
        } else {
            FileKind::Inode {
                ip: ip.as_ptr(),
                off: 0,
            }
        };
        (*f).readable = omode & O_WRONLY == 0;
        (*f).writable = omode & O_WRONLY != 0 || omode & O_RDWR != 0;

        if omode & O_TRUNC != 0 && (*ip.as_ptr()).kind == T_FILE {
            itrunc(ip.as_ptr());
        }
    }

    drop(ilock);
    let _ = ip.into_raw();
    Ok(fd as u64)
}

pub(crate) unsafe fn sys_mkdir() -> KResult<u64> {
    let mut path = [0u8; MAXPATH];

    unsafe { arg_str(0, &mut path)? };
    let _txn = Txn::begin();

    let _ip = unsafe { create(path.as_ptr().cast::<c_char>(), T_DIR, 0, 0) }.ok_or(Errno::Fault)?;
    Ok(0)
}

pub(crate) unsafe fn sys_mknod() -> KResult<u64> {
    let mut path = [0u8; MAXPATH];
    let major = unsafe { arg_i32(1) };
    let minor = unsafe { arg_i32(2) };
    unsafe { arg_str(0, &mut path)? };

    let _txn = Txn::begin();
    let _ip = unsafe {
        create(
            path.as_ptr().cast::<c_char>(),
            T_DEVICE,
            major as i16,
            minor as i16,
        )
    }
    .ok_or(Errno::Fault)?;
    Ok(0)
}

pub(crate) unsafe fn sys_chdir() -> KResult<u64> {
    let mut path = [0u8; MAXPATH];
    let p = unsafe { myproc() };

    unsafe { arg_str(0, &mut path)? };
    let _txn = Txn::begin();

    let ip = unsafe { namei(path.as_ptr().cast::<c_char>()) }.ok_or(Errno::Fault)?;

    {
        let _ilock = ip.lock();
        if unsafe { (*ip.as_ptr()).kind } != T_DIR {
            return Err(Errno::Fault);
        }
    }

    unsafe {
        iput((*p).cwd);
        (*p).cwd = ip.into_raw();
    }
    Ok(0)
}

struct ArgvPages {
    ptrs: [*mut c_char; MAXARG],
}

impl ArgvPages {
    const fn new() -> Self {
        Self {
            ptrs: [ptr::null_mut(); MAXARG],
        }
    }
}

impl Drop for ArgvPages {
    fn drop(&mut self) {
        for &p in &self.ptrs {
            if p.is_null() {
                break;
            }
            unsafe { kfree(p.cast::<c_void>()) };
        }
    }
}

pub(crate) unsafe fn sys_exec() -> KResult<u64> {
    let mut path = [0u8; MAXPATH];
    let uargv = unsafe { arg_addr(1) };
    let mut argv = ArgvPages::new();

    unsafe { arg_str(0, &mut path)? };

    let mut i = 0usize;
    loop {
        if i >= MAXARG {
            return Err(Errno::Fault);
        }

        let uarg = unsafe { fetchaddr(uargv.wrapping_add((i * 8) as u64))? };
        if uarg == 0 {
            argv.ptrs[i] = ptr::null_mut();
            break;
        }

        let Some(p) = (unsafe { kalloc() }).map(|p| p.cast::<c_char>()) else {
            return Err(Errno::NoMem);
        };
        let p = p.as_ptr();
        argv.ptrs[i] = p;

        unsafe { fetchstr(uarg, p.cast::<u8>(), PGSIZE)? };
        i += 1;
    }

    let ret = unsafe {
        load(
            path.as_ptr().cast::<c_char>(),
            argv.ptrs.as_ptr() as *const *const c_char,
        )?
    };
    Ok(ret as u64)
}

pub(crate) unsafe fn sys_pipe() -> KResult<u64> {
    let p = unsafe { myproc() };
    let fdarray = unsafe { arg_addr(0) };

    let (rf, wf) = unsafe { pipealloc()? };

    let Some(fd0) = (unsafe { fdalloc(rf) }) else {
        unsafe {
            fileclose(rf);
            fileclose(wf);
        }
        return Err(Errno::Fault);
    };

    let Some(fd1) = (unsafe { fdalloc(wf) }) else {
        unsafe {
            (*p).ofile[fd0 as usize] = ptr::null_mut();
            fileclose(rf);
            fileclose(wf);
        }
        return Err(Errno::Fault);
    };

    if unsafe {
        copyout(
            (*p).pagetable,
            (*p).sz,
            fdarray,
            &fd0 as *const c_int as *const u8,
            4,
        )
    }
    .is_err()
        || unsafe {
            copyout(
                (*p).pagetable,
                (*p).sz,
                fdarray.wrapping_add(4),
                &fd1 as *const c_int as *const u8,
                4,
            )
        }
        .is_err()
    {
        unsafe {
            (*p).ofile[fd0 as usize] = ptr::null_mut();
            (*p).ofile[fd1 as usize] = ptr::null_mut();
            fileclose(rf);
            fileclose(wf);
        }
        return Err(Errno::Fault);
    }

    Ok(0)
}
