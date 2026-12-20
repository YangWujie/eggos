//! Filesystem-related system calls.

use core::ffi::c_int;

use crate::abi::{O_CREATE, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY};
use crate::error::{Errno, KResult};
use crate::fs::file::{reserve_file_slot, FileKind};
use crate::fs::log::Txn;
use crate::fs::pipe::pipealloc;
use crate::fs::vfs::{dir, namei, InodeKind};
use crate::mm::kalloc::PhysPage;
use crate::param::{MAXARG, MAXPATH, NDEV, NOFILE};
use crate::proc::exec::{load, ExecArgs};
use crate::proc::process::CurrentProc;
use crate::syscall::dispatch::{arg_addr, arg_i32, arg_str, fetchaddr};

fn argfd(current: &CurrentProc, n: usize) -> Option<c_int> {
    let fd = arg_i32(current, n);

    if fd < 0 || fd as usize >= NOFILE {
        return None;
    }

    Some(fd)
}

pub(crate) fn sys_dup(current: &mut CurrentProc) -> KResult<u64> {
    let Some(fd) = argfd(current, 0) else {
        return Err(Errno::BadFd);
    };
    let Some(f) = current.fd_get(fd) else {
        return Err(Errno::BadFd);
    };

    let Some(newfd) = current.fd_install(f) else {
        return Err(Errno::Fault);
    };

    Ok(newfd as u64)
}

fn arg_count(current: &CurrentProc, n: usize) -> KResult<usize> {
    let count = arg_i32(current, n);
    if count < 0 {
        return Err(Errno::Inval);
    }
    Ok(count as usize)
}

pub(crate) fn sys_read(current: &mut CurrentProc) -> KResult<u64> {
    let p = arg_addr(current, 1);
    let n = arg_count(current, 2)?;

    let Some(fd) = argfd(current, 0) else {
        return Err(Errno::BadFd);
    };
    let Some(f) = current.fd_get(fd) else {
        return Err(Errno::BadFd);
    };

    Ok(f.read(current, p, n)? as u64)
}

pub(crate) fn sys_write(current: &mut CurrentProc) -> KResult<u64> {
    let p = arg_addr(current, 1);
    let n = arg_count(current, 2)?;

    let Some(fd) = argfd(current, 0) else {
        return Err(Errno::BadFd);
    };
    let Some(f) = current.fd_get(fd) else {
        return Err(Errno::BadFd);
    };

    Ok(f.write(current, p, n)? as u64)
}

pub(crate) fn sys_close(current: &mut CurrentProc) -> KResult<u64> {
    let Some(fd) = argfd(current, 0) else {
        return Err(Errno::BadFd);
    };
    let Some(f) = current.fd_take(fd) else {
        return Err(Errno::BadFd);
    };
    drop(f);
    Ok(0)
}

pub(crate) fn sys_fstat(current: &mut CurrentProc) -> KResult<u64> {
    let st = arg_addr(current, 1);

    let Some(fd) = argfd(current, 0) else {
        return Err(Errno::BadFd);
    };
    let Some(f) = current.fd_get(fd) else {
        return Err(Errno::BadFd);
    };

    f.stat(current, st)?;
    Ok(0)
}

pub(crate) fn sys_link(current: &mut CurrentProc) -> KResult<u64> {
    let mut old = [0u8; MAXPATH];
    let mut new = [0u8; MAXPATH];

    arg_str(current, 0, &mut old)?;
    arg_str(current, 1, &mut new)?;

    let _txn = Txn::begin();
    dir::link(current, &old, &new, &_txn)?;
    Ok(0)
}

pub(crate) fn sys_unlink(current: &mut CurrentProc) -> KResult<u64> {
    let mut path = [0u8; MAXPATH];

    arg_str(current, 0, &mut path)?;

    let _txn = Txn::begin();
    dir::unlink(current, &path, &_txn)?;
    Ok(0)
}

pub(crate) fn sys_open(current: &mut CurrentProc) -> KResult<u64> {
    let mut path = [0u8; MAXPATH];
    let omode = arg_i32(current, 1);
    arg_str(current, 0, &mut path)?;

    let _txn = Txn::begin();

    let mut ip = if omode & O_CREATE != 0 {
        dir::create(current, &path, InodeKind::File, 0, 0, &_txn).ok_or(Errno::Fault)?
    } else {
        namei(&path, current).ok_or(Errno::Fault)?.lock_owned()
    };

    if omode & O_CREATE == 0 && ip.kind() == InodeKind::Directory && omode != O_RDONLY {
        return Err(Errno::Fault);
    }

    if ip.kind() == InodeKind::Device {
        let major = ip.major();
        if major < 0 || major as usize >= NDEV {
            return Err(Errno::Fault);
        }
    }

    // Reserve both resources before any side effect (O_TRUNC). After this
    // point commit() and fd_install_at() are infallible, so a failed open
    // cannot truncate the file or drop a live FileRef (which could start a
    // nested transaction) inside this syscall's transaction.
    let Some(fd) = current.find_free_fd() else {
        return Err(Errno::Fault);
    };
    let Some(slot) = reserve_file_slot() else {
        return Err(Errno::NoMem);
    };

    if omode & O_TRUNC != 0 && ip.kind() == InodeKind::File {
        ip.truncate(&_txn);
    }

    let is_device = ip.kind() == InodeKind::Device;
    let major = ip.major();
    let ip_ref = ip.into_inode_ref();
    let kind = if is_device {
        FileKind::Device { ip: ip_ref, major }
    } else {
        FileKind::Inode(ip_ref)
    };
    let f = slot.commit(
        kind,
        omode & O_WRONLY == 0,
        omode & O_WRONLY != 0 || omode & O_RDWR != 0,
    );
    current.fd_install_at(fd, f);

    Ok(fd as u64)
}

pub(crate) fn sys_mkdir(current: &mut CurrentProc) -> KResult<u64> {
    let mut path = [0u8; MAXPATH];

    arg_str(current, 0, &mut path)?;
    let _txn = Txn::begin();

    let ip = dir::create(current, &path, InodeKind::Directory, 0, 0, &_txn).ok_or(Errno::Fault)?;
    drop(ip);
    Ok(0)
}

pub(crate) fn sys_mknod(current: &mut CurrentProc) -> KResult<u64> {
    let mut path = [0u8; MAXPATH];
    let (major, minor) = (arg_i32(current, 1), arg_i32(current, 2));
    arg_str(current, 0, &mut path)?;

    if !(0..=i16::MAX as c_int).contains(&major) || !(0..=i16::MAX as c_int).contains(&minor) {
        return Err(Errno::Inval);
    }

    let _txn = Txn::begin();
    let ip = dir::create(
        current,
        &path,
        InodeKind::Device,
        major as i16,
        minor as i16,
        &_txn,
    )
    .ok_or(Errno::Fault)?;
    drop(ip);
    Ok(0)
}

pub(crate) fn sys_chdir(current: &mut CurrentProc) -> KResult<u64> {
    let mut path = [0u8; MAXPATH];

    arg_str(current, 0, &mut path)?;
    let _txn = Txn::begin();

    let ip = namei(&path, current).ok_or(Errno::Fault)?;

    {
        let ilock = ip.lock();
        if ilock.kind() != InodeKind::Directory {
            return Err(Errno::Fault);
        }
    }

    drop(current.replace_cwd(Some(ip)));
    Ok(0)
}

pub(crate) fn sys_exec(current: &mut CurrentProc) -> KResult<u64> {
    let mut path = [0u8; MAXPATH];
    let uargv = arg_addr(current, 1);
    let mut argv = ExecArgs::new();

    arg_str(current, 0, &mut path)?;

    let mut i = 0usize;
    loop {
        if i >= MAXARG {
            return Err(Errno::Fault);
        }

        let uarg_addr = uargv.checked_add((i * 8) as u64).ok_or(Errno::Fault)?;
        let uarg = fetchaddr(current, uarg_addr)?;
        if uarg.is_null() {
            break;
        }

        let Some(mut page) = PhysPage::alloc() else {
            return Err(Errno::NoMem);
        };
        current.copyinstr(uarg, page.bytes_mut())?;
        argv.push(page)?;
        i += 1;
    }

    let ret = load(current, &path, &argv)?;
    Ok(ret as u64)
}

pub(crate) fn sys_pipe(current: &mut CurrentProc) -> KResult<u64> {
    let fdarray = arg_addr(current, 0);

    let (rf, wf) = pipealloc()?;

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
    if current.copyout(fdarray, &fds).is_err() {
        drop(current.fd_take(fd0));
        drop(current.fd_take(fd1));
        return Err(Errno::Fault);
    }

    Ok(0)
}
