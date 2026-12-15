//! ELF executable loading and `exec`.

use core::ffi::{c_char, c_int};
use core::ptr;

use crate::arch::riscv::{pg_round_up_checked, PGSIZE, PTE_W, PTE_X};
use crate::elf::{validate_elf_header, validate_load_segment, Elfhdr, Proghdr, ELF_PROG_LOAD};
use crate::error::{Errno, KResult};
use crate::fs::log::Txn;
use crate::fs::vfs::{namei, LockedInode};
use crate::mm::vm::{copyout, uvmalloc, uvmclear, walkaddr};
use crate::param::{MAXARG, TRAPFRAME, USERSTACK};
use crate::proc::process::{myproc, proc_freepagetable, proc_pagetable};
use crate::string::c_str_len_raw;

pub(crate) unsafe fn flags2perm(flags: c_int) -> c_int {
    let mut perm = 0u64;
    if flags & 0x1 != 0 {
        perm = PTE_X;
    }
    if flags & 0x2 != 0 {
        perm |= PTE_W;
    }
    perm as c_int
}

unsafe fn loadseg(
    pagetable: *mut u64,
    va: u64,
    ip: &mut LockedInode<'_>,
    offset: u32,
    sz: u32,
) -> KResult<()> {
    let mut i = 0u32;
    while i < sz {
        let va = va.checked_add(i as u64).ok_or(Errno::Fault)?;
        let pa = unsafe { walkaddr(pagetable, va) }.ok_or(Errno::Fault)?;
        let n = core::cmp::min(sz - i, PGSIZE as u32);
        let off = offset.checked_add(i).ok_or(Errno::Fault)?;

        if unsafe { ip.read(false, pa, off, n) }? != n {
            return Err(Errno::Fault);
        }
        i = i.checked_add(PGSIZE as u32).ok_or(Errno::Fault)?;
    }

    Ok(())
}

pub(crate) unsafe fn load(path: *const c_char, argv: *const *const c_char) -> KResult<c_int> {
    let mut p = unsafe { myproc() };
    let mut pagetable: *mut u64 = ptr::null_mut();
    let mut sz = 0u64;

    let result = 'body: {
        let mut elf = Elfhdr::default();

        {
            let _txn = Txn::begin();
            let Some(ip_ref) = (unsafe { namei(path) }) else {
                break 'body -1;
            };
            let mut ilock = ip_ref.lock();
            if unsafe {
                ilock.read(
                    false,
                    &mut elf as *mut Elfhdr as u64,
                    0,
                    core::mem::size_of::<Elfhdr>() as u32,
                )
            } != Ok(core::mem::size_of::<Elfhdr>() as u32)
            {
                break 'body -1;
            }

            if validate_elf_header(&elf).is_err() {
                break 'body -1;
            }

            pagetable = match unsafe { proc_pagetable(p.as_ptr()) } {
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
                    ilock.read(
                        false,
                        &mut ph as *mut Proghdr as u64,
                        off,
                        core::mem::size_of::<Proghdr>() as u32,
                    )
                } != Ok(core::mem::size_of::<Proghdr>() as u32)
                {
                    break 'body -1;
                }

                if ph.kind == ELF_PROG_LOAD {
                    let Ok(seg) = validate_load_segment(&ph, TRAPFRAME, PGSIZE) else {
                        break 'body -1;
                    };

                    let sz1 = match unsafe {
                        uvmalloc(pagetable, sz, seg.end, flags2perm(ph.flags as c_int))
                    } {
                        Ok(sz) => sz,
                        Err(_) => break 'body -1,
                    };
                    sz = sz1;

                    if unsafe {
                        loadseg(
                            pagetable,
                            seg.vaddr,
                            &mut ilock,
                            seg.file_off,
                            seg.file_size,
                        )
                    }
                    .is_err()
                    {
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

        let oldsz = p.sz();

        let Some(rounded_sz) = pg_round_up_checked(sz) else {
            break 'body -1;
        };
        sz = rounded_sz;
        let Some(stack_end) = sz.checked_add((USERSTACK + 1) * PGSIZE) else {
            break 'body -1;
        };
        if stack_end > TRAPFRAME {
            break 'body -1;
        }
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
            if argc >= MAXARG {
                break 'body -1;
            }
            let arg = unsafe { *argv.add(argc) };
            if arg.is_null() {
                break;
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

        unsafe { (*p.trapframe()).a1 = sp };

        let mut last = path;
        let mut s = path;
        while unsafe { *s } != 0 {
            if unsafe { *s } == b'/' {
                last = unsafe { s.add(1) };
            }
            s = unsafe { s.add(1) };
        }
        p.set_name(last);

        let oldpagetable = p.pagetable();
        p.set_pagetable(pagetable);
        p.set_sz(sz);
        unsafe {
            (*p.trapframe()).epc = elf.entry;
            (*p.trapframe()).sp = sp;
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
