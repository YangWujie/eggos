//! ELF executable loading and `exec`.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::ffi::c_int;

use crate::arch::riscv::{pg_round_up_checked, PGSIZE, PTE_W, PTE_X};
use crate::elf::{validate_elf_header, validate_load_segment, Elfhdr, Proghdr, ELF_PROG_LOAD};
use crate::error::{Errno, KResult};
use crate::fs::log::Txn;
use crate::fs::vfs::{namei, LockedInode};
use crate::mm::kalloc::PhysPage;
use crate::mm::vm::{PageTable, UserAddr};
use crate::param::{MAXARG, TRAPFRAME, USERSTACK};
use crate::proc::process::{myproc, proc_freepagetable, proc_pagetable};
use crate::string::{bytes_mut_of, c_str_len};

/// Owned, NUL-terminated argument strings collected for `exec`.
pub(crate) struct ExecArgs {
    pages: [Option<PhysPage>; MAXARG],
    len: usize,
}

impl ExecArgs {
    pub(crate) const fn new() -> Self {
        Self {
            pages: [const { None }; MAXARG],
            len: 0,
        }
    }

    pub(crate) fn push(&mut self, page: PhysPage) -> KResult<()> {
        let Some(slot) = self.pages.get_mut(self.len) else {
            return Err(Errno::Fault);
        };
        *slot = Some(page);
        self.len += 1;
        Ok(())
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn get(&self, index: usize) -> Option<&[u8]> {
        self.pages.get(index)?.as_ref().map(PhysPage::bytes)
    }
}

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
    pagetable: &PageTable,
    va: u64,
    ip: &mut LockedInode<'_>,
    offset: u32,
    sz: u32,
) -> KResult<()> {
    let mut i = 0u32;
    while i < sz {
        let va = va.checked_add(i as u64).ok_or(Errno::Fault)?;
        // SAFETY: `pagetable` is the new process page table created for this
        // exec and `va` is within a validated loadable segment mapping.
        let pa = unsafe { pagetable.walkaddr(va) }.ok_or(Errno::Fault)?;
        let n = core::cmp::min(sz - i, PGSIZE as u32);
        let off = offset.checked_add(i).ok_or(Errno::Fault)?;
        // SAFETY: `uvmalloc` mapped this fresh page writable for the segment;
        // `n <= PGSIZE` and no other reference to the page exists yet.
        let page = unsafe { core::slice::from_raw_parts_mut(pa as *mut u8, n as usize) };

        if ip.read_kernel(page, off)? != n {
            return Err(Errno::Fault);
        }
        i = i.checked_add(PGSIZE as u32).ok_or(Errno::Fault)?;
    }

    Ok(())
}

pub(crate) unsafe fn load(path: &[u8], argv: &ExecArgs) -> KResult<c_int> {
    let path = &path[..c_str_len(path)];
    // SAFETY: exec runs in the current process context.
    let mut p = unsafe { myproc() };
    let mut pagetable: Option<PageTable> = None;
    let mut sz = 0u64;

    let result = 'body: {
        let mut elf = Elfhdr::default();

        {
            let _txn = Txn::begin();
            let Some(ip_ref) = namei(path) else {
                break 'body -1;
            };
            let mut ilock = ip_ref.lock();
            let elf_size = core::mem::size_of::<Elfhdr>() as u32;
            // SAFETY: `Elfhdr` is a fixed-size POD header with no padding and
            // all byte patterns valid for its integer fields.
            if ilock.read_kernel(unsafe { bytes_mut_of(&mut elf) }, 0)? != elf_size {
                break 'body -1;
            }

            if validate_elf_header(&elf).is_err() {
                break 'body -1;
            }

            // SAFETY: creates a fresh page table for the current process's
            // existing trapframe page before installing it on success.
            let pt = match unsafe { proc_pagetable(p.trapframe_page()) } {
                Some(pt) => pt,
                None => break 'body -1,
            };
            pagetable = Some(pt);
            let pt = pagetable.as_ref().expect("new page table");

            let Ok(mut off) = u32::try_from(elf.phoff) else {
                break 'body -1;
            };
            let mut i = 0u16;
            while i < elf.phnum {
                let mut ph = Proghdr::default();
                let ph_size = core::mem::size_of::<Proghdr>() as u32;
                // SAFETY: `Proghdr` is a fixed-size POD header with no padding
                // and all byte patterns valid for its integer fields.
                if ilock.read_kernel(unsafe { bytes_mut_of(&mut ph) }, off)? != ph_size {
                    break 'body -1;
                }

                if ph.kind == ELF_PROG_LOAD {
                    let Ok(seg) = validate_load_segment(&ph, TRAPFRAME, PGSIZE) else {
                        break 'body -1;
                    };

                    let sz1 =
                        // SAFETY: `pt` is the privately owned new page table;
                        // segment bounds were validated by `validate_load_segment`.
                        match unsafe { pt.uvmalloc(sz, seg.end, flags2perm(ph.flags as c_int)) } {
                            Ok(sz) => sz,
                            Err(_) => break 'body -1,
                        };
                    sz = sz1;

                    // SAFETY: `loadseg` fills pages in the same private new
                    // page table for this validated segment.
                    if unsafe { loadseg(pt, seg.vaddr, &mut ilock, seg.file_off, seg.file_size) }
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
        let Some(pt) = pagetable.as_ref() else {
            break 'body -1;
        };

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
        // SAFETY: mapping the user stack into the privately owned new page
        // table; `stack_end` was bounds-checked against `TRAPFRAME`.
        let sz1 = match unsafe { pt.uvmalloc(sz, stack_end, PTE_W as c_int) } {
            Ok(sz) => sz,
            Err(_) => break 'body -1,
        };
        sz = sz1;
        // SAFETY: clears the user bit on the guard page just below the mapped
        // stack page range in `pt`.
        unsafe { pt.uvmclear(sz - (USERSTACK + 1) * PGSIZE) };

        let mut sp = sz;
        let stackbase = sp - USERSTACK * PGSIZE;
        let mut ustack = [0u8; (MAXARG + 1) * core::mem::size_of::<u64>()];
        let mut argc = 0usize;

        while argc < argv.len() {
            if argc >= MAXARG {
                break 'body -1;
            }
            let Some(arg) = argv.get(argc) else {
                break 'body -1;
            };

            let len = c_str_len(arg) as u64;
            let Some(next_sp) = len.checked_add(1).and_then(|n| sp.checked_sub(n)) else {
                break 'body -1;
            };
            sp = next_sp - (next_sp % 16);
            if sp < stackbase {
                break 'body -1;
            }
            let Some(bytes) = arg.get(..(len as usize + 1)) else {
                break 'body -1;
            };
            if pt.copyout(sz, UserAddr::new(sp), bytes).is_err() {
                break 'body -1;
            }

            let slot_start = argc * 8;
            ustack[slot_start..slot_start + 8].copy_from_slice(&sp.to_ne_bytes());
            argc += 1;
        }

        let terminator_start = argc * 8;
        ustack[terminator_start..terminator_start + 8].copy_from_slice(&0u64.to_ne_bytes());
        let Some(next_sp) = sp.checked_sub((argc as u64 + 1) * 8) else {
            break 'body -1;
        };
        sp = next_sp - (next_sp % 16);
        if sp < stackbase {
            break 'body -1;
        }
        let ustack_end = (argc + 1) * 8;
        if pt
            .copyout(sz, UserAddr::new(sp), &ustack[..ustack_end])
            .is_err()
        {
            break 'body -1;
        }

        p.trapframe_mut().a1 = sp;

        let last = match path.iter().rposition(|&b| b == b'/') {
            Some(index) => &path[index + 1..],
            None => path,
        };
        p.set_name(last);

        let Some(pt) = pagetable.take() else {
            break 'body -1;
        };
        let oldpagetable = p.replace_pagetable(pt);
        p.set_sz(sz);
        {
            let trapframe = p.trapframe_mut();
            trapframe.epc = elf.entry;
            trapframe.sp = sp;
        }
        if let Some(old) = oldpagetable {
            // SAFETY: the old page table is no longer installed in the current
            // process after `replace_pagetable`; free it with its old size.
            unsafe { proc_freepagetable(old, oldsz) };
        }

        argc as c_int
    };

    if result < 0 {
        if let Some(pagetable) = pagetable {
            // SAFETY: the new page table was never installed on the failure
            // path; free its mapped pages and page-table pages.
            unsafe { proc_freepagetable(pagetable, sz) };
        }
    }

    if result < 0 {
        Err(Errno::Fault)
    } else {
        Ok(result)
    }
}
