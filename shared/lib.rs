//! Shared ABI, on-disk filesystem definitions, and ELF validation used by the
//! kernel, userspace runtime, `mkfs`, and host tests.

#![no_std]

pub mod abi;
pub mod elf;
pub mod layout;

#[cfg(test)]
mod tests {
    use core::mem::size_of;

    use crate::abi::{Errno, Stat};
    use crate::layout::{
        compare_names, dinode_offset, fill_name, name_eq, Dinode, Dirent, Logheader, Superblock,
        BPB, BSIZE, DINODE_SIZE, DIRENT_SIZE, DIRSIZ, FSMAGIC, FSSIZE, IPB, LOGBLOCKS, MAXFILE,
        NINODES, T_DEVICE, T_DIR, T_FILE,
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

        let st = Stat {
            dev: 0x1122_3344,
            ino: 0x5566_7788,
            kind: 2,
            nlink: 3,
            size: 0x0102_0304_0506_0708,
        };
        let bytes = st.to_bytes();
        assert_eq!(&bytes[0..4], &st.dev.to_ne_bytes());
        assert_eq!(&bytes[4..8], &st.ino.to_ne_bytes());
        assert_eq!(&bytes[8..10], &st.kind.to_ne_bytes());
        assert_eq!(&bytes[10..12], &st.nlink.to_ne_bytes());
        assert_eq!(&bytes[12..16], &[0u8; 4]);
        assert_eq!(&bytes[16..24], &st.size.to_ne_bytes());
    }

    #[test]
    fn errno_codes_are_stable_and_negative_in_syscall_abi() {
        assert_eq!(Errno::Fault.code(), 14);
        assert_eq!(Errno::BadFd.code(), 9);
        assert_eq!(Errno::NoMem.code(), 12);
        assert_eq!(Errno::Inval.code(), 22);
        assert_eq!(Errno::NoSys.code(), 38);

        for e in [
            Errno::Fault,
            Errno::BadFd,
            Errno::NoMem,
            Errno::Inval,
            Errno::NoSys,
        ] {
            assert_eq!(e.neg_code(), -e.code());
            assert!(e.neg_code() < 0);
        }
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

        let mut lh = Logheader::empty();
        lh.n = LOGBLOCKS as i32;
        for (i, block) in lh.block.iter_mut().enumerate() {
            *block = i as i32;
        }
        assert!(lh.validate(2000));
        lh.block[LOGBLOCKS as usize - 1] = 2000;
        assert!(!lh.validate(2000));
    }

    #[test]
    fn directory_names_compare_and_fill() {
        assert_eq!(compare_names(b"abc", b"abc"), core::cmp::Ordering::Equal);
        assert!(name_eq(b"abc", b"abc\0ignored"));
        assert!(compare_names(b"abc", b"abd").is_lt());
        assert!(compare_names(b"abc", b"abcd").is_lt());
        assert!(compare_names(b"abcd", b"abc").is_gt());

        let mut dst = [0xffu8; DIRSIZ];
        fill_name(&mut dst, b"a-long-directory-name");
        assert_eq!(&dst, b"a-long-directo");
        assert!(name_eq(&dst, b"a-long-directory-name"));

        fill_name(&mut dst, b"abc");
        assert_eq!(&dst[..4], b"abc\0");
        assert_eq!(&dst[4..], &[0u8; DIRSIZ - 4]);
    }

    #[test]
    fn superblock_validates_geometry() {
        let valid = Superblock {
            magic: FSMAGIC,
            size: FSSIZE,
            nblocks: 1953,
            ninodes: NINODES,
            nlog: LOGBLOCKS + 1,
            logstart: 2,
            inodestart: 33,
            bmapstart: 46,
        };
        assert!(valid.validate());

        let mut sb = valid;
        sb.magic = 0;
        assert!(!sb.validate());
        let mut sb = valid;
        sb.size = FSSIZE + 1;
        assert!(!sb.validate());
        let mut sb = valid;
        sb.ninodes = NINODES + 1;
        assert!(!sb.validate());
        let mut sb = valid;
        sb.inodestart = sb.logstart;
        assert!(!sb.validate());
        let mut sb = valid;
        sb.bmapstart = FSSIZE;
        assert!(!sb.validate());
        let mut sb = valid;
        sb.size = 0;
        assert!(!sb.validate());
        let mut sb = valid;
        sb.nblocks = sb.size + 1;
        assert!(!sb.validate());
        let mut sb = valid;
        sb.ninodes = 0;
        assert!(!sb.validate());
        let mut sb = valid;
        sb.logstart = 1;
        assert!(!sb.validate());
        let mut sb = valid;
        sb.nlog = LOGBLOCKS;
        assert!(!sb.validate());
        let mut sb = valid;
        sb.inodestart = u32::MAX;
        assert!(!sb.validate());
        let mut sb = valid;
        sb.bmapstart = u32::MAX;
        assert!(!sb.validate());
    }

    #[test]
    fn block_address_helpers_match_layout() {
        let sb = Superblock {
            magic: FSMAGIC,
            size: FSSIZE,
            nblocks: 1953,
            ninodes: NINODES,
            nlog: LOGBLOCKS + 1,
            logstart: 2,
            inodestart: 33,
            bmapstart: 46,
        };
        assert_eq!(sb.inode_block(0), sb.inodestart);
        assert_eq!(sb.inode_block(IPB), sb.inodestart + 1);
        assert_eq!(sb.bitmap_block(0), sb.bmapstart);
        assert_eq!(sb.bitmap_block(BPB), sb.bmapstart + 1);

        assert_eq!(dinode_offset(0), 0);
        assert_eq!(dinode_offset(1), DINODE_SIZE);
        assert_eq!(dinode_offset(IPB), 0);
    }

    #[test]
    fn dinode_validation_checks_kind_nlink_and_size() {
        let mut d = Dinode::default();
        assert!(!d.is_valid_live());
        for kind in [T_DIR, T_FILE, T_DEVICE] {
            d.kind = kind;
            assert!(d.is_valid_live());
        }
        d.nlink = -1;
        assert!(!d.is_valid_live());
        d.nlink = 1;
        d.size = MAXFILE * BSIZE;
        assert!(d.is_valid_live());
        d.size += 1;
        assert!(!d.is_valid_live());
    }
}
