//! File system: blocks, inodes, directories, and path lookup.

#![warn(clippy::undocumented_unsafe_blocks)]

mod blocks;
mod inode;
mod path;

pub(crate) use blocks::fsinit;
pub use inode::Inode;
pub(crate) use inode::{ialloc, InodeRef, LockedInode, LockedInodeRef};
pub(crate) use path::{namei, namei_root, nameiparent};
