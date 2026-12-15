//! Shared ABI, on-disk filesystem definitions, and ELF validation used by the
//! kernel, userspace runtime, `mkfs`, and host tests.

#![no_std]

pub mod abi;
pub mod elf;
pub mod layout;

#[cfg(test)]
mod tests {
    use core::mem::size_of;

    use crate::abi::Stat;
    use crate::layout::{
        Dinode, Dirent, Logheader, Superblock, BSIZE, DINODE_SIZE, DIRENT_SIZE, IPB, LOGBLOCKS,
    };

    #[test]
    fn on_disk_and_abi_sizes_match_xv6_spec() {
        assert_eq!(size_of::<Superblock>(), 32);
        assert_eq!(size_of::<Dinode>(), 64);
        assert_eq!(size_of::<Dirent>(), 16);
        assert_eq!(size_of::<Stat>(), 24);
        assert!(size_of::<Logheader>() < BSIZE as usize);
        assert_eq!(BSIZE as usize % DINODE_SIZE, 0);
        assert_eq!(BSIZE as usize % DIRENT_SIZE, 0);
        assert_eq!(IPB, 16);
    }

    #[test]
    fn logheader_validates_count_and_blocks() {
        let mut lh = Logheader::empty();
        assert_eq!(lh.checked_len(), Some(0));
        assert!(lh.validate(2000));

        lh.n = -1;
        assert_eq!(lh.checked_len(), None);
        assert!(!lh.validate(2000));
        lh.n = LOGBLOCKS as i32 + 1;
        assert_eq!(lh.checked_len(), None);
        assert!(!lh.validate(2000));

        let mut lh = Logheader::empty();
        lh.n = 2;
        lh.block[0] = 10;
        lh.block[1] = 1999;
        assert!(lh.validate(2000));

        lh.block[1] = 2000;
        assert!(!lh.validate(2000));
        lh.block[1] = -1;
        assert!(!lh.validate(2000));
    }
}
