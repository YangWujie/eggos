//! ELF executable loading and `exec`.

use core::ffi::{c_char, c_int};
use core::ptr;

use crate::dev::printk::panic;
use crate::error::{Errno, KResult};
use crate::fs::log::Txn;
use crate::fs::vfs::{namei, readi, Inode, InodeGuard};
use crate::mm::vm::{copyout, uvmalloc, uvmclear, walkaddr};
use crate::proc::process::{myproc, proc_freepagetable, proc_pagetable};
use crate::string::{c_str_len_raw, copy_cstr_raw};

const ELF_MAGIC: u32 = 0x464c_457f;
const ELF_PROG_LOAD: u32 = 1;
const PGSIZE: u64 = 4096;
const MAXARG: usize = 32;
const USERSTACK: u64 = 1;

const PTE_W: u64 = 1 << 2;
const PTE_X: u64 = 1 << 3;

const A1_INDEX: usize = 10;
const SP_INDEX: usize = 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Elfhdr {
    magic: u32,
    elf: [u8; 12],
    kind: u16,
    machine: u16,
    version: u32,
    entry: u64,
    phoff: u64,
    shoff: u64,
    flags: u32,
    ehsize: u16,
    phentsize: u16,
    phnum: u16,
    shentsize: u16,
    shnum: u16,
    shstrndx: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Proghdr {
    kind: u32,
    flags: u32,
    off: u64,
    vaddr: u64,
    paddr: u64,
    filesz: u64,
    memsz: u64,
    align: u64,
}

const _: () = assert!(core::mem::size_of::<Elfhdr>() == 64);
const _: () = assert!(core::mem::size_of::<Proghdr>() == 56);

#[inline]
fn pg_round_up_checked(x: u64) -> Option<u64> {
    x.checked_add(PGSIZE - 1).map(|v| v & !(PGSIZE - 1))
}

#[no_mangle]
pub(crate) unsafe extern "C" fn flags2perm(flags: c_int) -> c_int {
    let mut perm = 0u64;
    if flags & 0x1 != 0 {
        perm = PTE_X;
    }
    if flags & 0x2 != 0 {
        perm |= PTE_W;
    }
    perm as c_int
}

unsafe fn loadseg(pagetable: *mut u64, va: u64, ip: *mut Inode, offset: u32, sz: u32) -> c_int {
    let mut i = 0u32;
    while i < sz {
        let pa = match unsafe { walkaddr(pagetable, va + i as u64) } {
            Some(pa) => pa,
            None => unsafe { panic(c"loadseg: address should exist".as_ptr()) },
        };

        let n = if sz - i < PGSIZE as u32 {
            sz - i
        } else {
            PGSIZE as u32
        };

        if unsafe { readi(ip, 0, pa, offset.wrapping_add(i), n) } != Ok(n) {
            return -1;
        }
        i += PGSIZE as u32;
    }

    0
}

pub(crate) unsafe fn load(path: *const c_char, argv: *const *const c_char) -> KResult<c_int> {
    let mut pagetable: *mut u64 = ptr::null_mut();
    let mut sz = 0u64;

    let result = 'body: {
        let mut elf = Elfhdr::default();

        {
            let _txn = Txn::begin();
            let ip = match unsafe { namei(path) } {
                Some(ip) => ip.as_ptr(),
                None => break 'body -1,
            };
            let _ilock = InodeGuard::lock_put(ip);
            if unsafe {
                readi(
                    ip,
                    0,
                    &mut elf as *mut Elfhdr as u64,
                    0,
                    core::mem::size_of::<Elfhdr>() as u32,
                )
            } != Ok(core::mem::size_of::<Elfhdr>() as u32)
            {
                break 'body -1;
            }

            if elf.magic != ELF_MAGIC {
                break 'body -1;
            }

            let p = unsafe { myproc() };
            pagetable = match unsafe { proc_pagetable(p) } {
                Some(pt) => pt.as_ptr(),
                None => break 'body -1,
            };

            let Ok(mut off) = u32::try_from(elf.phoff) else {
                break 'body -1;
            };
            let mut i = 0u16;
            while i < elf.phnum {
                let mut ph = Proghdr::default();
                if unsafe {
                    readi(
                        ip,
                        0,
                        &mut ph as *mut Proghdr as u64,
                        off,
                        core::mem::size_of::<Proghdr>() as u32,
                    )
                } != Ok(core::mem::size_of::<Proghdr>() as u32)
                {
                    break 'body -1;
                }

                if ph.kind == ELF_PROG_LOAD {
                    if ph.memsz < ph.filesz {
                        break 'body -1;
                    }

                    let end = match ph.vaddr.checked_add(ph.memsz) {
                        Some(end) => end,
                        None => break 'body -1,
                    };

                    if ph.vaddr % PGSIZE != 0 {
                        break 'body -1;
                    }

                    let Ok(ph_off) = u32::try_from(ph.off) else {
                        break 'body -1;
                    };
                    let Ok(ph_filesz) = u32::try_from(ph.filesz) else {
                        break 'body -1;
                    };

                    let sz1 = match unsafe {
                        uvmalloc(pagetable, sz, end, flags2perm(ph.flags as c_int))
                    } {
                        Ok(sz) => sz,
                        Err(_) => break 'body -1,
                    };
                    sz = sz1;

                    if unsafe { loadseg(pagetable, ph.vaddr, ip, ph_off, ph_filesz) } < 0 {
                        break 'body -1;
                    }
                }

                let Some(next_off) = off.checked_add(core::mem::size_of::<Proghdr>() as u32) else {
                    break 'body -1;
                };
                off = next_off;
                i += 1;
            }
        }

        let p = unsafe { myproc() };
        let oldsz = unsafe { (*p).sz };

        let Some(rounded_sz) = pg_round_up_checked(sz) else {
            break 'body -1;
        };
        sz = rounded_sz;
        let Some(stack_end) = sz.checked_add((USERSTACK + 1) * PGSIZE) else {
            break 'body -1;
        };
        let sz1 = match unsafe { uvmalloc(pagetable, sz, stack_end, PTE_W as c_int) } {
            Ok(sz) => sz,
            Err(_) => break 'body -1,
        };
        sz = sz1;
        unsafe { uvmclear(pagetable, sz - (USERSTACK + 1) * PGSIZE) };

        let mut sp = sz;
        let stackbase = sp - USERSTACK * PGSIZE;
        let mut ustack = [0u64; MAXARG + 1];
        let mut argc = 0usize;

        loop {
            let arg = unsafe { *argv.add(argc) };
            if arg.is_null() {
                break;
            }
            if argc >= MAXARG {
                break 'body -1;
            }

            let len = unsafe { c_str_len_raw(arg) } as u64;
            let Some(next_sp) = len.checked_add(1).and_then(|n| sp.checked_sub(n)) else {
                break 'body -1;
            };
            sp = next_sp - (next_sp % 16);
            if sp < stackbase {
                break 'body -1;
            }
            if unsafe { copyout(pagetable, sz, sp, arg, len + 1) }.is_err() {
                break 'body -1;
            }

            let Some(slot) = ustack.get_mut(argc) else {
                break 'body -1;
            };
            *slot = sp;
            argc += 1;
        }

        let Some(term) = ustack.get_mut(argc) else {
            break 'body -1;
        };
        *term = 0;
        let Some(next_sp) = sp.checked_sub((argc as u64 + 1) * 8) else {
            break 'body -1;
        };
        sp = next_sp - (next_sp % 16);
        if sp < stackbase {
            break 'body -1;
        }
        if unsafe {
            copyout(
                pagetable,
                sz,
                sp,
                ustack.as_ptr() as *const u8,
                (argc as u64 + 1) * 8,
            )
        }
        .is_err()
        {
            break 'body -1;
        }

        unsafe { (*(*p).trapframe).regs[A1_INDEX] = sp };

        let mut last = path;
        let mut s = path;
        while unsafe { *s } != 0 {
            if unsafe { *s } == b'/' {
                last = unsafe { s.add(1) };
            }
            s = unsafe { s.add(1) };
        }
        unsafe { copy_cstr_raw((*p).name.as_mut_ptr(), last, 16) };

        let oldpagetable = unsafe { (*p).pagetable };
        unsafe {
            (*p).pagetable = pagetable;
            (*p).sz = sz;
            (*(*p).trapframe).epc = elf.entry;
            (*(*p).trapframe).regs[SP_INDEX] = sp;
            proc_freepagetable(oldpagetable, oldsz);
        }

        argc as c_int
    };

    if result < 0 && !pagetable.is_null() {
        unsafe { proc_freepagetable(pagetable, sz) };
    }

    if result < 0 {
        Err(Errno::Fault)
    } else {
        Ok(result)
    }
}
