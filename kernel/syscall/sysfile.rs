//! Filesystem-related system calls.

use core::ffi::{c_char, c_int, c_void};
use core::ptr;

use crate::abi::{O_CREATE, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY};
use crate::arch::riscv::PGSIZE as PGSIZE_U64;
use crate::error::{Errno, KResult};
use crate::fs::file::{filealloc, FileKind};
use crate::fs::log::Txn;
use crate::fs::pipe::pipealloc;
use crate::fs::vfs::{
    ialloc, iput, namecmp, namei, nameiparent, InodeRef, LockedInode, LockedInodeRef,
};
use crate::fs_layout::{Dirent, DIRSIZ, T_DEVICE, T_DIR, T_FILE};
use crate::mm::kalloc::{kalloc, kfree};
use crate::mm::vm::copyout;
use crate::param::{MAXARG, MAXPATH, NDEV, NLINK_MAX, NOFILE};
use crate::proc::exec::load;
use crate::proc::process::{fd_get, fd_init, fd_install, fd_take, myproc};
use crate::syscall::dispatch::{arg_addr, arg_i32, arg_str, fetchaddr, fetchstr};

const PGSIZE: usize = PGSIZE_U64 as usize;

unsafe fn argfd(n: usize) -> Option<c_int> {
    let fd = unsafe { arg_i32(n) };

    if fd < 0 || fd as usize >= NOFILE {
        return None;
    }

    Some(fd)
}

pub(crate) unsafe fn sys_dup() -> KResult<u64> {
    let Some(fd) = (unsafe { argfd(0) }) else {
        return Err(Errno::BadFd);
    };
    let Some(f) = (unsafe { fd_get(fd) }) else {
        return Err(Errno::BadFd);
    };

    let Some(newfd) = (unsafe { fd_install(f) }) else {
        return Err(Errno::Fault);
    };

    Ok(newfd as u64)
}

pub(crate) unsafe fn sys_read() -> KResult<u64> {
    let p = unsafe { arg_addr(1) };
    let n = unsafe { arg_i32(2) };

    let Some(fd) = (unsafe { argfd(0) }) else {
        return Err(Errno::BadFd);
    };
    let Some(f) = (unsafe { fd_get(fd) }) else {
        return Err(Errno::BadFd);
    };

    Ok(unsafe { f.read(p, n)? } as u64)
}

pub(crate) unsafe fn sys_write() -> KResult<u64> {
    let p = unsafe { arg_addr(1) };
    let n = unsafe { arg_i32(2) };

    let Some(fd) = (unsafe { argfd(0) }) else {
        return Err(Errno::BadFd);
    };
    let Some(f) = (unsafe { fd_get(fd) }) else {
        return Err(Errno::BadFd);
    };

    Ok(unsafe { f.write(p, n)? } as u64)
}

pub(crate) unsafe fn sys_close() -> KResult<u64> {
    let Some(fd) = (unsafe { argfd(0) }) else {
        return Err(Errno::BadFd);
    };
    let Some(f) = (unsafe { fd_take(fd) }) else {
        return Err(Errno::BadFd);
    };
    drop(f);
    Ok(0)
}

pub(crate) unsafe fn sys_fstat() -> KResult<u64> {
    let st = unsafe { arg_addr(1) };

    let Some(fd) = (unsafe { argfd(0) }) else {
        return Err(Errno::BadFd);
    };
    let Some(f) = (unsafe { fd_get(fd) }) else {
        return Err(Errno::BadFd);
    };

    unsafe { f.stat(st)? };
    Ok(0)
}

fn rollback_link(ip: &InodeRef) -> KResult<u64> {
    let mut ilock = ip.lock();
    let nlink = ilock.nlink();
    ilock.set_nlink(nlink - 1);
    ilock.update();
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

    let (ip_dev, ip_inum) = {
        let mut ilock = ip.lock();
        if ilock.kind() == T_DIR || ilock.nlink() == NLINK_MAX {
            return Err(Errno::Fault);
        }

        let nlink = ilock.nlink();
        ilock.set_nlink(nlink + 1);
        ilock.update();
        (ilock.dev(), ilock.inum())
    };

    let Some(dp) = (unsafe {
        nameiparent(
            new.as_ptr().cast::<c_char>(),
            name.as_mut_ptr().cast::<c_char>(),
        )
    }) else {
        return rollback_link(&ip);
    };

    {
        let mut dlock = dp.lock();
        if dlock.nlink() == 0
            || dlock.dev() != ip_dev
            || unsafe { dlock.link(name.as_ptr().cast::<c_char>(), ip_inum) }.is_err()
        {
            drop(dlock);
            drop(dp);
            return rollback_link(&ip);
        }
    }

    Ok(0)
}

unsafe fn isdirempty_inode(dp: &mut LockedInode<'_>) -> bool {
    let n = core::mem::size_of::<Dirent>() as u32;
    let mut off = 2 * n;
    let size = dp.size();
    while off < size {
        let mut de = Dirent::default();
        if unsafe { dp.read(false, &mut de as *mut Dirent as u64, off, n) } != Ok(n) {
            panic!("isdirempty: readi");
        }
        if de.inum != 0 {
            return false;
        }
        off += n;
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

    let mut dlock = dp.lock();

    if unsafe { namecmp(name.as_ptr().cast::<c_char>(), c".".as_ptr()) }.is_eq()
        || unsafe { namecmp(name.as_ptr().cast::<c_char>(), c"..".as_ptr()) }.is_eq()
    {
        return Err(Errno::Fault);
    }

    let mut off = 0u32;
    let ip =
        unsafe { dlock.lookup(name.as_ptr().cast::<c_char>(), &mut off) }.ok_or(Errno::Fault)?;

    let mut ilock = ip.lock();
    if ilock.nlink() < 1 {
        panic!("unlink: nlink < 1");
    }
    if ilock.kind() == T_DIR && !unsafe { isdirempty_inode(&mut ilock) } {
        return Err(Errno::Fault);
    }

    let dirent_size = core::mem::size_of::<Dirent>() as u32;
    if unsafe { dlock.write(false, &mut de as *mut Dirent as u64, off, dirent_size) }
        != Ok(dirent_size)
    {
        panic!("unlink: writei");
    }

    if ilock.kind() == T_DIR {
        let nlink = dlock.nlink();
        dlock.set_nlink(nlink - 1);
        dlock.update();
    }
    drop(dlock);
    drop(dp);

    let nlink = ilock.nlink();
    ilock.set_nlink(nlink - 1);
    ilock.update();
    Ok(0)
}

unsafe fn create(path: *const c_char, kind: i16, major: i16, minor: i16) -> Option<LockedInodeRef> {
    let mut name = [0u8; DIRSIZ];
    let dp = unsafe { nameiparent(path, name.as_mut_ptr().cast::<c_char>()) }?;

    let mut dlock = dp.lock();
    if dlock.nlink() == 0 {
        return None;
    }
    if kind == T_DIR && dlock.nlink() == NLINK_MAX {
        return None;
    }

    if let Some(ip) = unsafe { dlock.lookup(name.as_ptr().cast::<c_char>(), ptr::null_mut()) } {
        drop(dlock);
        drop(dp);
        let ilock = ip.lock_owned();
        let existing_kind = ilock.kind();
        if kind == T_FILE && (existing_kind == T_FILE || existing_kind == T_DEVICE) {
            return Some(ilock);
        }
        return None;
    }

    let ip = unsafe { ialloc(dlock.dev(), kind) }?;
    let mut ip = ip.lock_owned();
    ip.set_device(major, minor);
    ip.set_nlink(1);
    ip.update();

    let mut cleanup = false;
    if kind == T_DIR {
        let inum = ip.inum();
        let parent_inum = dlock.inum();
        if unsafe { ip.link(c".".as_ptr(), inum) }.is_err()
            || unsafe { ip.link(c"..".as_ptr(), parent_inum) }.is_err()
        {
            cleanup = true;
        }
    }

    if !cleanup {
        let inum = ip.inum();
        if unsafe { dlock.link(name.as_ptr().cast::<c_char>(), inum) }.is_err() {
            cleanup = true;
        }
    }

    if cleanup {
        ip.set_nlink(0);
        ip.update();
        return None;
    }

    if kind == T_DIR {
        let nlink = dlock.nlink();
        dlock.set_nlink(nlink + 1);
        dlock.update();
    }

    drop(dlock);
    drop(dp);
    Some(ip)
}

pub(crate) unsafe fn sys_open() -> KResult<u64> {
    let mut path = [0u8; MAXPATH];
    let omode = unsafe { arg_i32(1) };
    unsafe { arg_str(0, &mut path)? };

    let _txn = Txn::begin();

    let mut ip = if omode & O_CREATE != 0 {
        unsafe { create(path.as_ptr().cast::<c_char>(), T_FILE, 0, 0) }.ok_or(Errno::Fault)?
    } else {
        unsafe { namei(path.as_ptr().cast::<c_char>()) }
            .ok_or(Errno::Fault)?
            .lock_owned()
    };

    if omode & O_CREATE == 0 && ip.kind() == T_DIR && omode != O_RDONLY {
        return Err(Errno::Fault);
    }

    if ip.kind() == T_DEVICE {
        let major = ip.major();
        if major < 0 || major as usize >= NDEV {
            return Err(Errno::Fault);
        }
    }

    let Some(f) = (unsafe { filealloc() }) else {
        return Err(Errno::NoMem);
    };
    let Some(fd) = (unsafe { fd_install(f) }) else {
        return Err(Errno::Fault);
    };

    if omode & O_TRUNC != 0 && ip.kind() == T_FILE {
        ip.truncate();
    }

    let is_device = ip.kind() == T_DEVICE;
    let major = ip.major();
    let ip_ref = ip.into_inode_ref();
    let kind = if is_device {
        FileKind::Device { ip: ip_ref, major }
    } else {
        FileKind::Inode(ip_ref)
    };
    unsafe {
        fd_init(
            fd,
            kind,
            omode & O_WRONLY == 0,
            omode & O_WRONLY != 0 || omode & O_RDWR != 0,
        );
    }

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
    let mut p = unsafe { myproc() };

    unsafe { arg_str(0, &mut path)? };
    let _txn = Txn::begin();

    let ip = unsafe { namei(path.as_ptr().cast::<c_char>()) }.ok_or(Errno::Fault)?;

    {
        let ilock = ip.lock();
        if ilock.kind() != T_DIR {
            return Err(Errno::Fault);
        }
    }

    unsafe { iput(p.cwd()) };
    p.set_cwd(ip.into_raw());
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

    let Some(fd0) = (unsafe { fd_install(rf) }) else {
        return Err(Errno::Fault);
    };

    let Some(fd1) = (unsafe { fd_install(wf) }) else {
        drop(unsafe { fd_take(fd0) });
        return Err(Errno::Fault);
    };

    if unsafe {
        copyout(
            p.pagetable(),
            p.sz(),
            fdarray,
            &fd0 as *const c_int as *const u8,
            4,
        )
    }
    .is_err()
        || unsafe {
            copyout(
                p.pagetable(),
                p.sz(),
                fdarray.wrapping_add(4),
                &fd1 as *const c_int as *const u8,
                4,
            )
        }
        .is_err()
    {
        drop(unsafe { fd_take(fd0) });
        drop(unsafe { fd_take(fd1) });
        return Err(Errno::Fault);
    }

    Ok(0)
}
