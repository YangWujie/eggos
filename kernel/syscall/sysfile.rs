//! Filesystem-related system calls.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::ffi::c_int;

use crate::abi::{O_CREATE, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY};
use crate::error::{Errno, KResult};
use crate::fs::file::{filealloc, FileKind};
use crate::fs::log::Txn;
use crate::fs::pipe::pipealloc;
use crate::fs::vfs::{ialloc, namei, nameiparent, InodeRef, LockedInode, LockedInodeRef};
use crate::fs_layout::{name_eq, Dirent, DIRSIZ, T_DEVICE, T_DIR, T_FILE};
use crate::mm::kalloc::PhysPage;
use crate::param::{MAXARG, MAXPATH, NDEV, NLINK_MAX, NOFILE};
use crate::proc::exec::{load, ExecArgs};
use crate::proc::process::myproc;
use crate::syscall::dispatch::{arg_addr, arg_i32, arg_str, fetchaddr};

unsafe fn argfd(n: usize) -> Option<c_int> {
    // SAFETY: syscall argument fetch from the current trapframe.
    let fd = unsafe { arg_i32(n) };

    if fd < 0 || fd as usize >= NOFILE {
        return None;
    }

    Some(fd)
}

pub(crate) unsafe fn sys_dup() -> KResult<u64> {
    // SAFETY: syscall argument fetch from the current trapframe.
    let Some(fd) = (unsafe { argfd(0) }) else {
        return Err(Errno::BadFd);
    };
    // SAFETY: syscall runs in current process context.
    let mut current = unsafe { myproc() };
    let Some(f) = current.fd_get(fd) else {
        return Err(Errno::BadFd);
    };

    let Some(newfd) = current.fd_install(f) else {
        return Err(Errno::Fault);
    };

    Ok(newfd as u64)
}

pub(crate) unsafe fn sys_read() -> KResult<u64> {
    // SAFETY: syscall arguments fetched from the current trapframe.
    let (p, n) = unsafe { (arg_addr(1), arg_i32(2)) };

    // SAFETY: syscall argument fetch from the current trapframe.
    let Some(fd) = (unsafe { argfd(0) }) else {
        return Err(Errno::BadFd);
    };
    // SAFETY: syscall runs in current process context.
    let Some(f) = (unsafe { myproc() }).fd_get(fd) else {
        return Err(Errno::BadFd);
    };

    // SAFETY: `FileRef` keeps the file resource alive for the read call.
    Ok(unsafe { f.read(p, n)? } as u64)
}

pub(crate) unsafe fn sys_write() -> KResult<u64> {
    // SAFETY: syscall arguments fetched from the current trapframe.
    let (p, n) = unsafe { (arg_addr(1), arg_i32(2)) };

    // SAFETY: syscall argument fetch from the current trapframe.
    let Some(fd) = (unsafe { argfd(0) }) else {
        return Err(Errno::BadFd);
    };
    // SAFETY: syscall runs in current process context.
    let Some(f) = (unsafe { myproc() }).fd_get(fd) else {
        return Err(Errno::BadFd);
    };

    // SAFETY: `FileRef` keeps the file resource alive for the write call.
    Ok(unsafe { f.write(p, n)? } as u64)
}

pub(crate) unsafe fn sys_close() -> KResult<u64> {
    // SAFETY: syscall argument fetch from the current trapframe.
    let Some(fd) = (unsafe { argfd(0) }) else {
        return Err(Errno::BadFd);
    };
    // SAFETY: syscall runs in current process context.
    let Some(f) = (unsafe { myproc() }).fd_take(fd) else {
        return Err(Errno::BadFd);
    };
    drop(f);
    Ok(0)
}

pub(crate) unsafe fn sys_fstat() -> KResult<u64> {
    // SAFETY: syscall argument fetch from the current trapframe.
    let st = unsafe { arg_addr(1) };

    // SAFETY: syscall argument fetch from the current trapframe.
    let Some(fd) = (unsafe { argfd(0) }) else {
        return Err(Errno::BadFd);
    };
    // SAFETY: syscall runs in current process context.
    let Some(f) = (unsafe { myproc() }).fd_get(fd) else {
        return Err(Errno::BadFd);
    };

    // SAFETY: `FileRef` keeps the file resource alive for the stat call.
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

    // SAFETY: syscall string arguments copied from current user memory.
    unsafe {
        arg_str(0, &mut old)?;
        arg_str(1, &mut new)?;
    }

    let _txn = Txn::begin();
    let ip = namei(&old).ok_or(Errno::Fault)?;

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

    let Some(dp) = nameiparent(&new, &mut name) else {
        return rollback_link(&ip);
    };

    {
        let mut dlock = dp.lock();
        if dlock.nlink() == 0 || dlock.dev() != ip_dev || dlock.link(&name, ip_inum).is_err() {
            drop(dlock);
            drop(dp);
            return rollback_link(&ip);
        }
    }

    Ok(0)
}

fn isdirempty_inode(dp: &mut LockedInode<'_>) -> bool {
    let n = core::mem::size_of::<Dirent>() as u32;
    let mut off = 2 * n;
    let size = dp.size();
    while off < size {
        let de = match dp.read_dirent(off) {
            Ok(de) => de,
            Err(_) => panic!("isdirempty: readi"),
        };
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

    // SAFETY: syscall string argument copied from current user memory.
    unsafe { arg_str(0, &mut path)? };

    let _txn = Txn::begin();
    let dp = nameiparent(&path, &mut name).ok_or(Errno::Fault)?;

    let mut dlock = dp.lock();

    if name_eq(&name, b".") || name_eq(&name, b"..") {
        return Err(Errno::Fault);
    }

    let (ip, off) = dlock.lookup(&name).ok_or(Errno::Fault)?;

    let mut ilock = ip.lock();
    if ilock.nlink() < 1 {
        panic!("unlink: nlink < 1");
    }
    if ilock.kind() == T_DIR && !isdirempty_inode(&mut ilock) {
        return Err(Errno::Fault);
    }

    if dlock.write_dirent(&Dirent::default(), off).is_err() {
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

unsafe fn create(path: &[u8], kind: i16, major: i16, minor: i16) -> Option<LockedInodeRef> {
    let mut name = [0u8; DIRSIZ];
    let dp = nameiparent(path, &mut name)?;

    let mut dlock = dp.lock();
    if dlock.nlink() == 0 {
        return None;
    }
    if kind == T_DIR && dlock.nlink() == NLINK_MAX {
        return None;
    }

    if let Some((ip, _)) = dlock.lookup(&name) {
        drop(dlock);
        drop(dp);
        let ilock = ip.lock_owned();
        let existing_kind = ilock.kind();
        if kind == T_FILE && (existing_kind == T_FILE || existing_kind == T_DEVICE) {
            return Some(ilock);
        }
        return None;
    }

    let ip = ialloc(dlock.dev(), kind)?;
    let mut ip = ip.lock_owned();
    ip.set_device(major, minor);
    ip.set_nlink(1);
    ip.update();

    let mut cleanup = false;
    if kind == T_DIR {
        let inum = ip.inum();
        let parent_inum = dlock.inum();
        if ip.link(b".", inum).is_err() || ip.link(b"..", parent_inum).is_err() {
            cleanup = true;
        }
    }

    if !cleanup {
        let inum = ip.inum();
        if dlock.link(&name, inum).is_err() {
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
    // SAFETY: syscall arguments fetched from the current trapframe.
    let omode = unsafe { arg_i32(1) };
    // SAFETY: syscall string argument copied from current user memory.
    unsafe { arg_str(0, &mut path)? };

    let _txn = Txn::begin();

    let mut ip = if omode & O_CREATE != 0 {
        // SAFETY: create operates on the current filesystem transaction and
        // returns an owned locked inode reference.
        unsafe { create(&path, T_FILE, 0, 0) }.ok_or(Errno::Fault)?
    } else {
        namei(&path).ok_or(Errno::Fault)?.lock_owned()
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

    // SAFETY: file allocation returns a fresh slot owned by `f` until installed.
    let Some(f) = (unsafe { filealloc() }) else {
        return Err(Errno::NoMem);
    };
    // SAFETY: syscall runs in current process context.
    let mut current = unsafe { myproc() };
    let Some(fd) = current.fd_install(f) else {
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
    current.fd_init(
        fd,
        kind,
        omode & O_WRONLY == 0,
        omode & O_WRONLY != 0 || omode & O_RDWR != 0,
    );

    Ok(fd as u64)
}

pub(crate) unsafe fn sys_mkdir() -> KResult<u64> {
    let mut path = [0u8; MAXPATH];

    // SAFETY: syscall string argument copied from current user memory.
    unsafe { arg_str(0, &mut path)? };
    let _txn = Txn::begin();

    // SAFETY: create operates on the current filesystem transaction and
    // returns an owned locked inode reference.
    let _ip = unsafe { create(&path, T_DIR, 0, 0) }.ok_or(Errno::Fault)?;
    Ok(0)
}

pub(crate) unsafe fn sys_mknod() -> KResult<u64> {
    let mut path = [0u8; MAXPATH];
    // SAFETY: syscall arguments fetched from the current trapframe.
    let (major, minor) = unsafe { (arg_i32(1), arg_i32(2)) };
    // SAFETY: syscall string argument copied from current user memory.
    unsafe { arg_str(0, &mut path)? };

    if !(0..=i16::MAX as c_int).contains(&major) || !(0..=i16::MAX as c_int).contains(&minor) {
        return Err(Errno::Inval);
    }

    let _txn = Txn::begin();
    // SAFETY: create operates on the current filesystem transaction and
    // returns an owned locked inode reference.
    let _ip = unsafe { create(&path, T_DEVICE, major as i16, minor as i16) }.ok_or(Errno::Fault)?;
    Ok(0)
}

pub(crate) unsafe fn sys_chdir() -> KResult<u64> {
    let mut path = [0u8; MAXPATH];
    // SAFETY: syscall runs in current process context.
    let mut p = unsafe { myproc() };

    // SAFETY: syscall string argument copied from current user memory.
    unsafe { arg_str(0, &mut path)? };
    let _txn = Txn::begin();

    let ip = namei(&path).ok_or(Errno::Fault)?;

    {
        let ilock = ip.lock();
        if ilock.kind() != T_DIR {
            return Err(Errno::Fault);
        }
    }

    drop(p.replace_cwd(Some(ip)));
    Ok(0)
}

pub(crate) unsafe fn sys_exec() -> KResult<u64> {
    let mut path = [0u8; MAXPATH];
    // SAFETY: syscall argument fetch from the current trapframe.
    let uargv = unsafe { arg_addr(1) };
    let mut argv = ExecArgs::new();

    // SAFETY: syscall string argument copied from current user memory.
    unsafe { arg_str(0, &mut path)? };

    // SAFETY: syscall runs in current process context.
    let p = unsafe { myproc() };
    let sz = p.sz();
    let pt = p.pagetable();
    let mut i = 0usize;
    loop {
        if i >= MAXARG {
            return Err(Errno::Fault);
        }

        // SAFETY: `uargv` was obtained from the syscall and `fetchaddr`
        // validates the current user address range before reading.
        let uarg = unsafe { fetchaddr(uargv.wrapping_add((i * 8) as u64))? };
        if uarg.is_null() {
            break;
        }

        let Some(mut page) = PhysPage::alloc() else {
            return Err(Errno::NoMem);
        };
        pt.copyinstr(sz, uarg, page.bytes_mut())?;
        argv.push(page)?;
        i += 1;
    }

    // SAFETY: `load` replaces the current process image using an owned
    // argument list and validated path.
    let ret = unsafe { load(&path, &argv)? };
    Ok(ret as u64)
}

pub(crate) unsafe fn sys_pipe() -> KResult<u64> {
    // SAFETY: syscall runs in current process context.
    let mut current = unsafe { myproc() };
    // SAFETY: syscall argument fetch from the current trapframe.
    let fdarray = unsafe { arg_addr(0) };

    // SAFETY: allocates fresh pipe/file resources owned by the returned values.
    let (rf, wf) = unsafe { pipealloc()? };

    let Some(fd0) = current.fd_install(rf) else {
        return Err(Errno::Fault);
    };

    let Some(fd1) = current.fd_install(wf) else {
        drop(current.fd_take(fd0));
        return Err(Errno::Fault);
    };

    let mut fds = [0u8; 8];
    fds[..4].copy_from_slice(&fd0.to_ne_bytes());
    fds[4..].copy_from_slice(&fd1.to_ne_bytes());
    if current
        .pagetable()
        .copyout(current.sz(), fdarray, &fds)
        .is_err()
    {
        drop(current.fd_take(fd0));
        drop(current.fd_take(fd1));
        return Err(Errno::Fault);
    }

    Ok(0)
}
