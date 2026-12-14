//! Shared ABI and on-disk filesystem definitions used by the kernel,
//! userspace runtime, and `mkfs`.

#![no_std]

pub mod abi;
pub mod layout;

#[cfg(test)]
mod tests {
    use core::mem::size_of;

    use crate::abi::Stat;
    use crate::layout::{Dinode, Dirent, Superblock, BSIZE, DINODE_SIZE, DIRENT_SIZE, IPB};

    #[test]
    fn on_disk_and_abi_sizes_match_xv6_spec() {
        assert_eq!(size_of::<Superblock>(), 32);
        assert_eq!(size_of::<Dinode>(), 64);
        assert_eq!(size_of::<Dirent>(), 16);
        assert_eq!(size_of::<Stat>(), 24);
        assert_eq!(BSIZE as usize % DINODE_SIZE, 0);
        assert_eq!(BSIZE as usize % DIRENT_SIZE, 0);
        assert_eq!(IPB, 16);
    }
}
