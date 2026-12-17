//! Directory entries and directory mutation operations.

use crate::error::{Errno, KResult};
use crate::fs::log::Txn;
use crate::fs_layout::{compare_names, fill_name, name_eq, Dirent, DIRSIZ};
use crate::param::NLINK_MAX;
use crate::proc::process::CurrentProc;
use crate::string::{bytes_mut_of, bytes_of};

use super::blocks::sb;
use super::inode::{ialloc, iget, InodeKind, InodeRef, LockedInode, LockedInodeRef};
use super::path::{namei, nameiparent};

impl LockedInode<'_> {
    fn read_dirent(&mut self, off: u32) -> KResult<Dirent> {
        let mut de = Dirent::default();
        let n = core::mem::size_of::<Dirent>();
        // SAFETY: `Dirent` is a fixed-size POD on-disk struct with no padding.
        if self.read_kernel(unsafe { bytes_mut_of(&mut de) }, off)? != n as u32 {
            return Err(Errno::Fault);
        }
        Ok(de)
    }

    fn write_dirent(&mut self, de: &Dirent, off: u32, txn: &Txn) -> KResult<()> {
        let n = core::mem::size_of::<Dirent>();
        // SAFETY: `Dirent` is fully initialized POD with no padding bytes.
        if self.write_kernel(unsafe { bytes_of(de) }, off, txn)? != n as u32 {
            return Err(Errno::Fault);
        }
        Ok(())
    }

    pub(super) fn lookup(&mut self, name: &[u8]) -> Option<(InodeRef, u32)> {
        if self.kind() != InodeKind::Directory {
            panic!("dirlookup not DIR");
        }

        let size = self.size();
        let mut off = 0u32;
        while off < size {
            let de = match self.read_dirent(off) {
                Ok(de) => de,
                Err(_) => panic!("dirlookup read"),
            };

            if de.inum != 0 && compare_names(name, &de.name).is_eq() {
                let inum = de.inum as u32;
                if inum >= sb().ninodes {
                    return None;
                }
                return iget(self.dev(), inum).map(|ip| (ip, off));
            }

            off += core::mem::size_of::<Dirent>() as u32;
        }

        None
    }

    fn link(&mut self, name: &[u8], inum: u32, txn: &Txn) -> KResult<()> {
        if self.lookup(name).is_some() {
            return Err(Errno::Fault);
        }

        let mut de = Dirent::default();
        let mut off = 0u32;
        let size = self.size();
        let n = core::mem::size_of::<Dirent>() as u32;
        while off < size {
            de = match self.read_dirent(off) {
                Ok(de) => de,
                Err(_) => panic!("dirlink read"),
            };
            if de.inum == 0 {
                break;
            }
            off += n;
        }

        fill_name(&mut de.name, name);
        de.inum = inum as u16;

        if self.write_dirent(&de, off, txn).is_err() {
            return Err(Errno::Fault);
        }

        Ok(())
    }
}

fn rollback_link(ip: &InodeRef, txn: &Txn) -> KResult<()> {
    let mut ilock = ip.lock();
    let nlink = ilock.nlink();
    ilock.set_nlink(nlink - 1);
    ilock.update(txn);
    Err(Errno::Fault)
}

pub(crate) fn link(current: &CurrentProc, old: &[u8], new: &[u8], txn: &Txn) -> KResult<()> {
    let ip = namei(old, current).ok_or(Errno::Fault)?;

    let (ip_dev, ip_inum) = {
        let mut ilock = ip.lock();
        if ilock.kind() == InodeKind::Directory || ilock.nlink() == NLINK_MAX {
            return Err(Errno::Fault);
        }

        let nlink = ilock.nlink();
        ilock.set_nlink(nlink + 1);
        ilock.update(txn);
        (ilock.dev(), ilock.inum())
    };

    let mut name = [0u8; DIRSIZ];
    let Some(dp) = nameiparent(new, current, &mut name) else {
        return rollback_link(&ip, txn);
    };

    {
        let mut dlock = dp.lock();
        if dlock.nlink() == 0 || dlock.dev() != ip_dev || dlock.link(&name, ip_inum, txn).is_err() {
            drop(dlock);
            drop(dp);
            return rollback_link(&ip, txn);
        }
    }

    Ok(())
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

pub(crate) fn unlink(current: &CurrentProc, path: &[u8], txn: &Txn) -> KResult<()> {
    let mut name = [0u8; DIRSIZ];
    let dp = nameiparent(path, current, &mut name).ok_or(Errno::Fault)?;

    let mut dlock = dp.lock();

    if name_eq(&name, b".") || name_eq(&name, b"..") {
        return Err(Errno::Fault);
    }

    let (ip, off) = dlock.lookup(&name).ok_or(Errno::Fault)?;

    let mut ilock = ip.lock();
    if ilock.nlink() < 1 {
        panic!("unlink: nlink < 1");
    }
    if ilock.kind() == InodeKind::Directory && !isdirempty_inode(&mut ilock) {
        return Err(Errno::Fault);
    }

    if dlock.write_dirent(&Dirent::default(), off, txn).is_err() {
        panic!("unlink: writei");
    }

    if ilock.kind() == InodeKind::Directory {
        let nlink = dlock.nlink();
        dlock.set_nlink(nlink - 1);
        dlock.update(txn);
    }
    drop(dlock);
    drop(dp);

    let nlink = ilock.nlink();
    ilock.set_nlink(nlink - 1);
    ilock.update(txn);
    Ok(())
}

pub(crate) fn create(
    current: &CurrentProc,
    path: &[u8],
    kind: InodeKind,
    major: i16,
    minor: i16,
    txn: &Txn,
) -> Option<LockedInodeRef> {
    let mut name = [0u8; DIRSIZ];
    let dp = nameiparent(path, current, &mut name)?;

    let mut dlock = dp.lock();
    if dlock.nlink() == 0 {
        return None;
    }
    if kind == InodeKind::Directory && dlock.nlink() == NLINK_MAX {
        return None;
    }

    if let Some((ip, _)) = dlock.lookup(&name) {
        drop(dlock);
        drop(dp);
        let ilock = ip.lock_owned();
        let existing_kind = ilock.kind();
        if kind == InodeKind::File
            && (existing_kind == InodeKind::File || existing_kind == InodeKind::Device)
        {
            return Some(ilock);
        }
        return None;
    }

    let ip = ialloc(dlock.dev(), kind, txn)?;
    let mut ip = ip.lock_owned();
    ip.set_device(major, minor);
    ip.set_nlink(1);
    ip.update(txn);

    let mut cleanup = false;
    if kind == InodeKind::Directory {
        let inum = ip.inum();
        let parent_inum = dlock.inum();
        if ip.link(b".", inum, txn).is_err() || ip.link(b"..", parent_inum, txn).is_err() {
            cleanup = true;
        }
    }

    if !cleanup {
        let inum = ip.inum();
        if dlock.link(&name, inum, txn).is_err() {
            cleanup = true;
        }
    }

    if cleanup {
        ip.set_nlink(0);
        ip.update(txn);
        return None;
    }

    if kind == InodeKind::Directory {
        let nlink = dlock.nlink();
        dlock.set_nlink(nlink + 1);
        dlock.update(txn);
    }

    drop(dlock);
    drop(dp);
    Some(ip)
}
