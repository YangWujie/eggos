//! Path lookup and name resolution.

use crate::fs_layout::{fill_name, DIRSIZ, ROOTDEV, ROOTINO};
use crate::proc::process::CurrentProc;
use crate::string::c_str_len;

use super::inode::{iget, InodeKind, InodeRef};

#[inline]
fn path_prefix(path: &[u8]) -> &[u8] {
    &path[..c_str_len(path)]
}

fn namex(
    path: &[u8],
    current: Option<&CurrentProc>,
    parent_only: bool,
    name: &mut [u8; DIRSIZ],
) -> Option<InodeRef> {
    let path = path_prefix(path);
    let mut rest = path;
    let mut ip = if path.first() == Some(&b'/') {
        iget(ROOTDEV, ROOTINO)?
    } else {
        current?.dup_cwd()?
    };

    while !rest.is_empty() {
        while rest.first() == Some(&b'/') {
            rest = &rest[1..];
        }
        if rest.is_empty() {
            break;
        }

        let end = rest.iter().position(|&b| b == b'/').unwrap_or(rest.len());
        let component = &rest[..end];
        let mut after = &rest[end..];
        while after.first() == Some(&b'/') {
            after = &after[1..];
        }

        let mut ilock = ip.lock();
        if ilock.kind() != InodeKind::Directory || ilock.nlink() == 0 {
            return None;
        }
        if parent_only && after.is_empty() {
            fill_name(name, component);
            drop(ilock);
            return Some(ip);
        }

        let (next, _) = ilock.lookup(component)?;
        drop(ilock);
        ip = next;
        rest = after;
    }

    if parent_only {
        return None;
    }

    Some(ip)
}

pub(crate) fn namei(path: &[u8], current: &CurrentProc) -> Option<InodeRef> {
    let mut name = [0u8; DIRSIZ];
    namex(path, Some(current), false, &mut name)
}

pub(super) fn nameiparent(
    path: &[u8],
    current: &CurrentProc,
    name: &mut [u8; DIRSIZ],
) -> Option<InodeRef> {
    namex(path, Some(current), true, name)
}

/// Resolve an absolute path without a current process (boot-time root lookup).
pub(crate) fn namei_root(path: &[u8]) -> Option<InodeRef> {
    let mut name = [0u8; DIRSIZ];
    namex(path, None, false, &mut name)
}
