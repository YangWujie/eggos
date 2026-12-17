//! File system: blocks, inodes, directories, and path lookup.

mod blocks;
pub(crate) mod dir;
mod inode;
mod path;

pub(crate) use blocks::fsinit;
pub use inode::Inode;
pub(crate) use inode::{InodeKind, InodeRef};
pub(crate) use path::{namei, namei_root};
