//! Superblock state, block allocation, and inode block mapping.

use core::ffi::c_int;

use crate::fs::bio::bread;
use crate::fs::log::{initlog, log_write, log_write_with_access, Txn, TxnAccess};
use crate::fs_layout::{Superblock, BPB, NDIRECT, NINDIRECT};
use crate::kprintln;
use crate::sync::once::OnceInit;

use super::inode::{ireclaim, update_inode_with_access, InodeData};

static SB: OnceInit<Superblock> = OnceInit::new();

#[inline]
pub(super) fn sb() -> &'static Superblock {
    SB.get()
}

#[inline]
pub(super) fn iblock(inum: u32) -> u32 {
    sb().inode_block(inum)
}

#[inline]
fn bblock(b: u32) -> u32 {
    sb().bitmap_block(b)
}

#[inline]
fn validate_data_block(block: u32, what: &'static str) {
    if block >= sb().size {
        panic!("{}: invalid block {}", what, block);
    }
}

fn readsb(dev: u32) -> Superblock {
    let bp = bread(dev, 1);
    bp.read_at::<Superblock>(0)
}

pub(crate) unsafe fn fsinit(dev: c_int) {
    let sbp = readsb(dev as u32);
    if !sbp.validate() {
        panic!("invalid file system");
    }
    // SAFETY: single-hart boot runs before any other hart or process reads SB.
    unsafe { SB.init(sbp) };

    initlog(dev, &sbp);
    ireclaim(dev);
}

fn bzero(dev: u32, bno: u32, txn: &Txn) {
    validate_data_block(bno, "bzero");
    let mut bp = bread(dev, bno);
    bp.zero();
    log_write(&mut bp, txn);
}

fn balloc(dev: u32, txn: &Txn) -> Option<u32> {
    let sbp = sb();
    let mut b = 0u32;

    while b < sbp.size {
        let mut bp = bread(dev, bblock(b));
        let mut bi = 0u32;

        while bi < BPB && b + bi < sbp.size {
            let m = 1u8 << (bi % 8);
            let idx = (bi / 8) as usize;

            if bp.data()[idx] & m == 0 {
                bp.data_mut()[idx] |= m;
                log_write(&mut bp, txn);
                drop(bp);
                bzero(dev, b + bi, txn);
                return Some(b + bi);
            }
            bi += 1;
        }

        b += BPB;
    }

    kprintln!("balloc: out of blocks");
    None
}

fn bfree(dev: u32, b: u32, access: TxnAccess<'_>) {
    validate_data_block(b, "bfree");
    let mut bp = bread(dev, bblock(b));
    let bi = b % BPB;
    let m = 1u8 << (bi % 8);
    let idx = (bi / 8) as usize;

    if bp.data()[idx] & m == 0 {
        panic!("freeing free block");
    }

    bp.data_mut()[idx] &= !m;
    log_write_with_access(&mut bp, access);
}

pub(super) fn bmap_read_locked(cache: &InodeData, bn: u32) -> Option<u32> {
    let dev = cache.dev;

    if bn < NDIRECT as u32 {
        let addr = cache.addrs[bn as usize];
        if addr == 0 {
            return None;
        }
        validate_data_block(addr, "bmap read");
        return Some(addr);
    }

    let bn = bn - NDIRECT as u32;
    if bn < NINDIRECT as u32 {
        let indirect = cache.addrs[NDIRECT];
        if indirect == 0 {
            return None;
        }
        validate_data_block(indirect, "bmap read");
        let bp = bread(dev, indirect);
        let offset = bn as usize * core::mem::size_of::<u32>();
        let addr = bp.read_at::<u32>(offset);
        if addr == 0 {
            return None;
        }
        validate_data_block(addr, "bmap read");
        return Some(addr);
    }

    panic!("bmap: out of range");
}

pub(super) fn bmap_locked(cache: &mut InodeData, bn: u32, txn: &Txn) -> Option<u32> {
    let dev = cache.dev;

    if bn < NDIRECT as u32 {
        let idx = bn as usize;
        let mut addr = cache.addrs[idx];
        if addr == 0 {
            let a = balloc(dev, txn)?;
            addr = a;
            cache.addrs[idx] = addr;
        } else {
            validate_data_block(addr, "bmap");
        }
        return Some(addr);
    }

    let bn = bn - NDIRECT as u32;
    if bn < NINDIRECT as u32 {
        let mut addr = cache.addrs[NDIRECT];
        if addr == 0 {
            let a = balloc(dev, txn)?;
            addr = a;
            cache.addrs[NDIRECT] = addr;
        } else {
            validate_data_block(addr, "bmap");
        }

        let mut bp = bread(dev, addr);
        let offset = bn as usize * core::mem::size_of::<u32>();
        let mut addr = bp.read_at::<u32>(offset);
        if addr == 0 {
            let new_addr = balloc(dev, txn)?;
            addr = new_addr;
            bp.write_at(offset, addr);
            log_write(&mut bp, txn);
        } else {
            validate_data_block(addr, "bmap");
        }
        return Some(addr);
    }

    panic!("bmap: out of range");
}

pub(super) fn itrunc_locked(cache: &mut InodeData, access: TxnAccess<'_>) {
    let dev = cache.dev;

    for i in 0..NDIRECT {
        let addr = cache.addrs[i];
        if addr != 0 {
            bfree(dev, addr, access);
            cache.addrs[i] = 0;
        }
    }

    let indirect = cache.addrs[NDIRECT];
    if indirect != 0 {
        validate_data_block(indirect, "itrunc");
        let bp = bread(dev, indirect);
        let mut j = 0usize;
        while j < NINDIRECT {
            let addr = bp.read_at::<u32>(j * core::mem::size_of::<u32>());
            if addr != 0 {
                bfree(dev, addr, access);
            }
            j += 1;
        }
        drop(bp);
        bfree(dev, indirect, access);
        cache.addrs[NDIRECT] = 0;
    }

    cache.size = 0;
    update_inode_with_access(cache, access);
}
