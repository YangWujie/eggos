//! User address spaces and user/kernel memory copies.

use core::ptr;

use crate::arch::riscv::{pg_round_down, pg_round_up, pte2pa, MAXVA, PGSIZE, PTE_U, PTE_V, PTE_W};
use crate::error::{Errno, KResult};
use crate::mm::kalloc::PhysPage;
use crate::param::{TRAMPOLINE, TRAPFRAME};

use super::pagetable::{PageTable, PtePerm};

/// A user virtual address supplied across the syscall boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UserAddr(u64);

impl UserAddr {
    #[inline]
    pub(crate) const fn new(addr: u64) -> Self {
        Self(addr)
    }

    #[inline]
    pub(crate) const fn is_null(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub(crate) const fn wrapping_add(self, offset: u64) -> Self {
        Self(self.0.wrapping_add(offset))
    }

    /// Validate that `[self, self + len)` lies within the process's user space.
    #[inline]
    pub(crate) fn check_range(self, psz: u64, len: u64) -> KResult<()> {
        if self.0 >= psz || self.0.checked_add(len).is_none_or(|end| end > psz) {
            Err(Errno::Fault)
        } else {
            Ok(())
        }
    }
}

/// Owned user address space: page table plus tracked user size.
///
/// The fixed trampoline and trapframe mappings are created and removed by this
/// type and do not own their target pages. User pages in `[0, round_up(sz))`
/// belong to the table and are freed when the table is dropped.
pub(crate) struct UserSpace {
    pt: PageTable,
    sz: u64,
}

impl UserSpace {
    /// Create a user address space with the trampoline and trapframe mappings.
    ///
    /// # Safety
    ///
    /// `trapframe` must stay at its physical address until this `UserSpace` is
    /// dropped. The table is not installed on any hart.
    pub(crate) unsafe fn new(trapframe: &PhysPage) -> Option<Self> {
        let mut space = Self {
            pt: PageTable::create()?,
            sz: 0,
        };

        let trampoline_addr = ptr::addr_of!(trampoline) as u64;
        // SAFETY: UserSpace owns the fresh page table while installing the non-owning trampoline mapping.
        if unsafe {
            space.pt.map(
                TRAMPOLINE,
                trampoline_addr,
                PGSIZE,
                PtePerm::R.union(PtePerm::X),
                false,
            )
        }
        .is_err()
        {
            return None;
        }

        // SAFETY: UserSpace owns the fresh page table while installing the non-owning trapframe mapping.
        if unsafe {
            space.pt.map(
                TRAPFRAME,
                trapframe.addr(),
                PGSIZE,
                PtePerm::R.union(PtePerm::W),
                false,
            )
        }
        .is_err()
        {
            return None;
        }

        Some(space)
    }

    #[inline]
    pub(crate) fn sz(&self) -> u64 {
        self.sz
    }

    #[inline]
    pub(crate) fn make_satp(&self) -> u64 {
        self.pt.make_satp()
    }

    /// Advance the logical size without mapping pages (lazy `sbrk` growth or
    /// rounding an executable segment end up to a page boundary).
    pub(crate) fn set_sz(&mut self, newsz: u64) {
        if newsz < self.sz || newsz > TRAPFRAME {
            fail("UserSpace::set_sz");
        }
        self.sz = newsz;
    }

    #[inline]
    fn unmap_range(&mut self, start: u64, end: u64) {
        if start < end {
            let npages = (end - start) / PGSIZE;
            // SAFETY: `self` exclusively owns the page table and fixed mappings
            // are outside the caller's validated user range.
            unsafe { self.pt.uvmunmap(start, npages, true) };
        }
    }

    /// Grow the user address space to `newsz`, zeroing newly allocated pages.
    pub(crate) fn uvmalloc(&mut self, newsz: u64, xperm: PtePerm) -> KResult<()> {
        if newsz > TRAPFRAME {
            return Err(Errno::Inval);
        }
        if newsz < self.sz {
            return Ok(());
        }

        let oldsz = pg_round_up(self.sz);
        let mut a = oldsz;

        while a < newsz {
            let Some(mut mem) = PhysPage::alloc() else {
                self.unmap_range(oldsz, a);
                return Err(Errno::NoMem);
            };
            mem.zero();

            // SAFETY: this exclusively owned user space is mapping a fresh
            // zeroed physical page at an unmapped user address.
            if unsafe {
                self.pt
                    .map(a, mem.addr(), PGSIZE, PtePerm::R.union(xperm), true)
            }
            .is_err()
            {
                drop(mem);
                self.unmap_range(oldsz, a);
                return Err(Errno::NoMem);
            }
            let _ = mem.into_addr();

            a += PGSIZE;
        }

        self.sz = newsz;
        Ok(())
    }

    /// Shrink the user address space to `newsz`, freeing fully unmapped pages.
    pub(crate) fn uvmdealloc(&mut self, newsz: u64) {
        if newsz >= self.sz {
            return;
        }

        let new_up = pg_round_up(newsz);
        let old_up = pg_round_up(self.sz);
        if new_up < old_up {
            // SAFETY: the range is owned by this space and was mapped above
            // `newsz`; freeing its leaf pages is safe.
            unsafe {
                self.pt.uvmunmap(new_up, (old_up - new_up) / PGSIZE, true);
            }
        }
        self.sz = newsz;
    }

    /// Copy the parent's user pages into a fresh destination user space.
    pub(crate) fn uvmcopy(&self, new: &mut UserSpace) -> KResult<()> {
        if new.sz != 0 {
            fail("uvmcopy: non-empty destination");
        }

        let mut i = 0u64;
        while i < self.sz {
            let Some(pte) = self.pt.lookup(i) else {
                i += PGSIZE;
                continue;
            };
            let value = *pte;
            if value & PTE_V == 0 {
                i += PGSIZE;
                continue;
            }

            let pa = pte2pa(value);
            let perm = PtePerm::from_flags(value);
            let user = value & PTE_U != 0;
            let Some(mut mem) = PhysPage::alloc() else {
                new.unmap_range(0, i);
                return Err(Errno::NoMem);
            };

            // SAFETY: the parent's page table owns a valid mapped page at this
            // address; `mem` exclusively owns the fresh destination page.
            unsafe { mem.copy_from_phys(pa) };

            // SAFETY: the destination is a fresh user space being populated in
            // order at an unmapped address.
            if unsafe { new.pt.map(i, mem.addr(), PGSIZE, perm, user) }.is_err() {
                drop(mem);
                new.unmap_range(0, i);
                return Err(Errno::NoMem);
            }
            let _ = mem.into_addr();

            i += PGSIZE;
        }

        new.sz = self.sz;
        Ok(())
    }

    /// Clear the user bit on the page-table entry for `va`.
    pub(crate) fn uvmclear(&mut self, va: u64) {
        let Some(pte) = self.pt.lookup_mut(va) else {
            fail("uvmclear");
        };
        *pte &= !PTE_U;
    }

    /// Fill a validated segment's mapped user pages from a callback.
    ///
    /// `va` must be page-aligned and the range must lie below `TRAPFRAME`.
    /// The callback receives the segment offset and a mutable view of the
    /// corresponding mapped user page bytes.
    pub(crate) fn write_segment_pages<F>(
        &mut self,
        va: u64,
        len: u32,
        mut write_page: F,
    ) -> KResult<()>
    where
        F: FnMut(u32, &mut [u8]) -> KResult<()>,
    {
        if !va.is_multiple_of(PGSIZE) {
            return Err(Errno::Inval);
        }
        let end = va.checked_add(len as u64).ok_or(Errno::Fault)?;
        if end > TRAPFRAME {
            return Err(Errno::Fault);
        }

        let mut i = 0u32;
        while i < len {
            let page_va = va.checked_add(i as u64).ok_or(Errno::Fault)?;
            let pa = self.walkaddr(page_va).ok_or(Errno::Fault)?;
            let n = core::cmp::min(len - i, PGSIZE as u32);
            // SAFETY: the range below TRAPFRAME is mapped by this exclusively
            // borrowed UserSpace and `walkaddr` returned its private physical
            // user page; the closure only borrows the view for this call.
            let page = unsafe { core::slice::from_raw_parts_mut(pa as *mut u8, n as usize) };
            write_page(i, page)?;
            i = i.checked_add(PGSIZE as u32).ok_or(Errno::Fault)?;
        }

        Ok(())
    }

    /// Resolve a mapped user virtual address to its physical address.
    fn walkaddr(&self, va: u64) -> Option<u64> {
        if va >= MAXVA {
            return None;
        }
        let pte = self.pt.lookup(va)?;
        let value = *pte;
        if value & PTE_V == 0 || value & PTE_U == 0 {
            return None;
        }
        Some(pte2pa(value))
    }

    /// Copy kernel bytes to this process's user memory.
    pub(crate) fn copyout(&mut self, dst: UserAddr, src: &[u8]) -> KResult<()> {
        self.copyout_raw(dst.0, src.as_ptr(), src.len() as u64)
    }

    fn copyout_raw(&mut self, mut dstva: u64, mut src: *const u8, mut len: u64) -> KResult<()> {
        while len > 0 {
            let va0 = pg_round_down(dstva);
            if va0 >= MAXVA {
                return Err(Errno::Fault);
            }

            let pa0 = match self.walkaddr(va0) {
                Some(pa) => pa,
                None => match self.vmfault(va0, false) {
                    Some(pa) => pa,
                    None => return Err(Errno::Fault),
                },
            };

            let Some(pte) = self.pt.lookup(va0) else {
                return Err(Errno::Fault);
            };
            if *pte & PTE_W == 0 {
                return Err(Errno::Fault);
            }

            let mut n = PGSIZE - (dstva - va0);
            if n > len {
                n = len;
            }

            // SAFETY: `pa0` is a valid mapped destination page and `src` points
            // to `len >= n` readable bytes; the copy stays within the page.
            unsafe { ptr::copy(src, (pa0 + (dstva - va0)) as *mut u8, n as usize) };

            len -= n;
            // SAFETY: `n <= len` bytes were just consumed from `src`.
            src = unsafe { src.add(n as usize) };
            dstva = va0 + PGSIZE;
        }

        Ok(())
    }

    /// Copy user bytes into a kernel buffer.
    pub(crate) fn copyin(&mut self, src: UserAddr, dst: &mut [u8]) -> KResult<()> {
        self.copyin_raw(dst.as_mut_ptr(), src.0, dst.len() as u64)
    }

    fn copyin_raw(&mut self, mut dst: *mut u8, mut srcva: u64, mut len: u64) -> KResult<()> {
        while len > 0 {
            let va0 = pg_round_down(srcva);
            let pa0 = match self.walkaddr(va0) {
                Some(pa) => pa,
                None => match self.vmfault(va0, true) {
                    Some(pa) => pa,
                    None => return Err(Errno::Fault),
                },
            };

            let mut n = PGSIZE - (srcva - va0);
            if n > len {
                n = len;
            }

            // SAFETY: `pa0` is a valid mapped source page and `dst` points to
            // `len >= n` writable bytes; the copy stays within the page.
            unsafe { ptr::copy((pa0 + (srcva - va0)) as *const u8, dst, n as usize) };

            len -= n;
            // SAFETY: `n <= len` bytes were just consumed from `dst`.
            dst = unsafe { dst.add(n as usize) };
            srcva = va0 + PGSIZE;
        }

        Ok(())
    }

    /// Copy a NUL-terminated user string into a kernel buffer.
    pub(crate) fn copyinstr(&mut self, src: UserAddr, dst: &mut [u8]) -> KResult<()> {
        let mut srcva = src.0;
        let mut copied = 0usize;
        let mut got_null = false;

        while !got_null && copied < dst.len() {
            let va0 = pg_round_down(srcva);
            let pa0 = match self.walkaddr(va0) {
                Some(pa) => pa,
                None => match self.vmfault(va0, true) {
                    Some(pa) => pa,
                    None => return Err(Errno::Fault),
                },
            };

            let mut n = PGSIZE - (srcva - va0);
            let remaining = (dst.len() - copied) as u64;
            if n > remaining {
                n = remaining;
            }

            let mut p = (pa0 + (srcva - va0)) as *const u8;
            while n > 0 {
                // SAFETY: `p` stays within the mapped source page for `n`
                // bytes, and the remaining destination length was bounded above.
                let c = unsafe { *p };
                if c == 0 {
                    dst[copied] = 0;
                    got_null = true;
                    break;
                }
                dst[copied] = c;
                copied += 1;
                n -= 1;
                // SAFETY: `n > 0` before decrement, so the next byte is within
                // the current source page.
                p = unsafe { p.add(1) };
            }

            srcva = va0 + PGSIZE;
        }

        if got_null {
            Ok(())
        } else {
            Err(Errno::Fault)
        }
    }

    /// Lazily allocate and map a user page on a fault.
    pub(crate) fn vmfault(&mut self, va: u64, _read: bool) -> Option<u64> {
        if va >= self.sz {
            return None;
        }

        let va = pg_round_down(va);
        if self.ismapped(va) {
            return None;
        }

        let mut mem = PhysPage::alloc()?;
        mem.zero();

        // SAFETY: `&mut self` exclusively owns this user space and `va < sz`
        // was checked against the tracked user range.
        if unsafe {
            self.pt
                .map(va, mem.addr(), PGSIZE, PtePerm::R.union(PtePerm::W), true)
        }
        .is_err()
        {
            drop(mem);
            return None;
        }

        let addr = mem.addr();
        let _ = mem.into_addr();
        Some(addr)
    }

    fn ismapped(&self, va: u64) -> bool {
        let Some(pte) = self.pt.lookup(va) else {
            return false;
        };
        *pte & PTE_V != 0
    }
}

impl Drop for UserSpace {
    fn drop(&mut self) {
        // SAFETY: `UserSpace` is dropped once and exclusively owns the table.
        // Fixed mappings are non-owning aliases and are removed before freeing
        // the owned user pages; dropping `pt` then releases the page-table tree.
        unsafe {
            self.pt.uvmunmap(TRAMPOLINE, 1, false);
            self.pt.uvmunmap(TRAPFRAME, 1, false);
        }
        if self.sz > 0 {
            // SAFETY: the user range in `[0, round_up(sz))` is owned by this
            // page table and is freed before the page-table tree drops.
            unsafe {
                self.pt.uvmunmap(0, pg_round_up(self.sz) / PGSIZE, true);
            }
        }
    }
}

extern "C" {
    static trampoline: u8;
}

fn fail(msg: &'static str) -> ! {
    panic!("{}", msg);
}
