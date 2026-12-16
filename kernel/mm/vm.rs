//! Virtual memory: Sv39 page tables, user mappings, and user/kernel copies.
//!
//! # Safety invariants
//!
//! `PageTable` is a move-only handle referring to a page-aligned physical root
//! page owned by the process or kernel. `UserSpace` owns a user page-table
//! root together with the tracked user size; dropping it unmaps the fixed
//! trampoline/trapframe entries, frees all tracked user pages, and releases
//! the page-table pages. Page-table walks and raw physical copies are only
//! valid while the owning process has exclusive access to its page table (or
//! while the kernel page table is fixed after boot); all user-supplied
//! addresses go through `UserAddr` validation before raw physical copies.

use core::ffi::c_int;
use core::mem::ManuallyDrop;
use core::ptr::{self, NonNull};

use crate::arch::riscv::{
    pa2pte, pg_round_down, pg_round_up, pte2pa, pte_flags, px, sfence_vma, w_satp, MAXVA, PGSIZE,
    PTE_R, PTE_U, PTE_V, PTE_W, PTE_X,
};
use crate::error::{Errno, KResult};
use crate::mm::kalloc::PhysPage;
use crate::param::{KERNBASE, PHYSTOP, PLIC, TRAMPOLINE, TRAPFRAME, UART0, VIRTIO0};
use crate::proc::process::{proc_mapstacks, TrapframePage};
use crate::sync::spinlock::SpinLock;

type Pte = u64;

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

/// A move-only handle to an Sv39 page-table root page.
pub(crate) struct PageTable {
    root: NonNull<Pte>,
}

// SAFETY: page-table roots are physical kernel addresses valid across harts;
// mutation through a handle is serialized by the owning process or by the
// single-hart boot initialization path.
unsafe impl Send for PageTable {}

impl PageTable {
    pub(crate) unsafe fn create() -> Option<Self> {
        let mut root = PhysPage::alloc()?;
        root.zero();
        let root = NonNull::new(root.into_ptr().cast::<Pte>()).expect("page-table root");
        Some(Self { root })
    }

    #[inline]
    fn root(&self) -> *mut Pte {
        self.root.as_ptr()
    }

    #[inline]
    pub(crate) fn make_satp(&self) -> u64 {
        crate::arch::riscv::make_satp(self.root)
    }

    unsafe fn walk(&self, va: u64, alloc: bool) -> Option<NonNull<Pte>> {
        unsafe { Self::walk_root(self.root(), va, alloc) }
    }

    unsafe fn walk_root(table: *mut Pte, va: u64, alloc: bool) -> Option<NonNull<Pte>> {
        if va >= MAXVA {
            fail("walk");
        }

        let mut table = table;
        let mut level = 2u32;
        while level > 0 {
            let pte = unsafe { table.add(px(level, va)) };

            if unsafe { *pte } & PTE_V != 0 {
                table = pte2pa(unsafe { *pte }) as *mut Pte;
            } else {
                if !alloc {
                    return None;
                }
                let mut child = PhysPage::alloc()?;
                child.zero();
                let child = child.into_ptr().cast::<Pte>();
                unsafe { *pte = pa2pte(child as u64) | PTE_V };
                table = child;
            }

            level -= 1;
        }

        NonNull::new(unsafe { table.add(px(0, va)) })
    }

    unsafe fn walkaddr(&self, va: u64) -> Option<u64> {
        if va >= MAXVA {
            return None;
        }

        let pte = (unsafe { self.walk(va, false) })?;
        let value = unsafe { *pte.as_ptr() };
        if value & PTE_V == 0 || value & PTE_U == 0 {
            return None;
        }
        Some(pte2pa(value))
    }

    unsafe fn map(&self, va: u64, pa: u64, size: u64, perm: c_int) -> KResult<()> {
        if !va.is_multiple_of(PGSIZE) {
            fail("mappages: va not aligned");
        }
        if !size.is_multiple_of(PGSIZE) {
            fail("mappages: size not aligned");
        }
        if size == 0 {
            fail("mappages: size");
        }

        let mut a = va;
        let mut pa = pa;
        let last = va + size - PGSIZE;

        loop {
            let Some(pte) = (unsafe { self.walk(a, true) }) else {
                return Err(Errno::NoMem);
            };
            let pte = pte.as_ptr();
            if unsafe { *pte } & PTE_V != 0 {
                fail("mappages: remap");
            }
            unsafe { *pte = pa2pte(pa) | perm as u64 | PTE_V };

            if a == last {
                break;
            }
            a += PGSIZE;
            pa += PGSIZE;
        }

        Ok(())
    }

    pub(crate) unsafe fn kvmmap(&self, va: u64, pa: u64, size: u64, perm: c_int) {
        if unsafe { self.map(va, pa, size, perm) }.is_err() {
            fail("kvmmap");
        }
    }

    unsafe fn uvmunmap(&self, va: u64, npages: u64, do_free: bool) {
        if !va.is_multiple_of(PGSIZE) {
            fail("uvmunmap: not aligned");
        }

        let mut a = va;
        let limit = va + npages * PGSIZE;
        while a < limit {
            let Some(pte) = (unsafe { self.walk(a, false) }) else {
                a += PGSIZE;
                continue;
            };
            let pte = pte.as_ptr();
            if unsafe { *pte } & PTE_V == 0 {
                a += PGSIZE;
                continue;
            }

            if do_free {
                let pa = pte2pa(unsafe { *pte });
                unsafe { drop(PhysPage::from_phys(pa)) };
            }
            unsafe { *pte = 0 };

            a += PGSIZE;
        }
    }

    unsafe fn uvmfree(self, sz: u64) {
        if sz > 0 {
            unsafe { self.uvmunmap(0, pg_round_up(sz) / PGSIZE, true) };
        }
        unsafe { freewalk(self.root()) };
    }
}

/// Owned user address space: page table plus tracked user size.
///
/// The fixed trampoline and trapframe mappings are created and removed by this
/// type and do not own their target pages. User pages in `[0, round_up(sz))`
/// belong to the table and are freed when the table is dropped.
pub(crate) struct UserSpace {
    pt: ManuallyDrop<PageTable>,
    sz: u64,
}

impl UserSpace {
    /// Create a user address space with the trampoline and trapframe mappings.
    ///
    /// # Safety
    ///
    /// `trapframe` must stay at its physical address until this `UserSpace` is
    /// dropped. The table is not installed on any hart.
    pub(crate) unsafe fn new(trapframe: &TrapframePage) -> Option<Self> {
        let pt = unsafe { PageTable::create() }?;
        let space = Self {
            pt: ManuallyDrop::new(pt),
            sz: 0,
        };

        let trampoline_addr = ptr::addr_of!(trampoline) as u64;
        if unsafe {
            space.pt.map(
                TRAMPOLINE,
                trampoline_addr,
                PGSIZE,
                (PTE_R | PTE_X) as c_int,
            )
        }
        .is_err()
        {
            return None;
        }

        if unsafe {
            space.pt.map(
                TRAPFRAME,
                trapframe.page_addr(),
                PGSIZE,
                (PTE_R | PTE_W) as c_int,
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
    fn unmap_range(&self, start: u64, end: u64) {
        if start < end {
            let npages = (end - start) / PGSIZE;
            // SAFETY: `self` exclusively owns the page table and fixed mappings
            // are outside the caller's validated user range.
            unsafe { self.pt.uvmunmap(start, npages, true) };
        }
    }

    /// Grow the user address space to `newsz`, zeroing newly allocated pages.
    pub(crate) fn uvmalloc(&mut self, newsz: u64, xperm: c_int) -> KResult<()> {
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
                self.pt.map(
                    a,
                    mem.addr(),
                    PGSIZE,
                    (PTE_R | PTE_U | xperm as u64) as c_int,
                )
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
            let Some(pte) = (unsafe { self.pt.walk(i, false) }) else {
                i += PGSIZE;
                continue;
            };
            let pte = pte.as_ptr();
            let value = unsafe { *pte };
            if value & PTE_V == 0 {
                i += PGSIZE;
                continue;
            }

            let pa = pte2pa(value);
            let flags = pte_flags(value);
            let Some(mut mem) = PhysPage::alloc() else {
                new.unmap_range(0, i);
                return Err(Errno::NoMem);
            };

            // SAFETY: the parent's page table owns a valid mapped page at this
            // address; `mem` exclusively owns the fresh destination page.
            unsafe { mem.copy_from_phys(pa) };

            // SAFETY: the destination is a fresh user space being populated in
            // order at an unmapped address.
            if unsafe { new.pt.map(i, mem.addr(), PGSIZE, flags as c_int) }.is_err() {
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
        let Some(pte) = (unsafe { self.pt.walk(va, false) }) else {
            fail("uvmclear");
        };
        let pte = pte.as_ptr();
        // SAFETY: `&mut self` exclusively owns the page table and the entry at
        // `va` was found by walking this table.
        unsafe { *pte &= !PTE_U };
    }

    /// Resolve a mapped user virtual address to its physical address.
    pub(crate) fn walkaddr(&self, va: u64) -> Option<u64> {
        // SAFETY: `self` owns a valid page-table root.
        unsafe { self.pt.walkaddr(va) }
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

            let Some(pte) = (unsafe { self.pt.walk(va0, false) }) else {
                return Err(Errno::Fault);
            };
            let pte = pte.as_ptr();
            if unsafe { *pte } & PTE_W == 0 {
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
                .map(va, mem.addr(), PGSIZE, (PTE_W | PTE_U | PTE_R) as c_int)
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
        let Some(pte) = (unsafe { self.pt.walk(va, false) }) else {
            return false;
        };
        // SAFETY: `self` owns a valid page-table root and `walk` returned a
        // pointer to its leaf PTE.
        (unsafe { *pte.as_ptr() }) & PTE_V != 0
    }
}

impl Drop for UserSpace {
    fn drop(&mut self) {
        // SAFETY: `UserSpace` is dropped once and exclusively owns the table.
        // Fixed mappings are non-owning aliases and are removed before freeing
        // the owned user pages and page-table pages.
        let pt = unsafe { ManuallyDrop::take(&mut self.pt) };
        unsafe {
            pt.uvmunmap(TRAMPOLINE, 1, false);
            pt.uvmunmap(TRAPFRAME, 1, false);
            pt.uvmfree(self.sz);
        }
    }
}

static KERNEL_PAGETABLE: SpinLock<Option<PageTable>> = SpinLock::new_with(b"pagetable\0", None);

extern "C" {
    static etext: u8;
    static trampoline: u8;
}

fn fail(msg: &'static str) -> ! {
    panic!("{}", msg);
}

unsafe fn kvmmake() -> PageTable {
    let kpgtbl = (unsafe { PageTable::create() }).unwrap_or_else(|| fail("kvmmake"));

    unsafe {
        kpgtbl.kvmmap(UART0 as u64, UART0 as u64, PGSIZE, (PTE_R | PTE_W) as c_int);
        kpgtbl.kvmmap(
            VIRTIO0 as u64,
            VIRTIO0 as u64,
            PGSIZE,
            (PTE_R | PTE_W) as c_int,
        );
        kpgtbl.kvmmap(
            PLIC as u64,
            PLIC as u64,
            0x400_0000,
            (PTE_R | PTE_W) as c_int,
        );

        let etext_addr = ptr::addr_of!(etext) as u64;
        kpgtbl.kvmmap(
            KERNBASE,
            KERNBASE,
            etext_addr - KERNBASE,
            (PTE_R | PTE_X) as c_int,
        );
        kpgtbl.kvmmap(
            etext_addr,
            etext_addr,
            PHYSTOP - etext_addr,
            (PTE_R | PTE_W) as c_int,
        );

        let trampoline_addr = ptr::addr_of!(trampoline) as u64;
        kpgtbl.kvmmap(
            TRAMPOLINE,
            trampoline_addr,
            PGSIZE,
            (PTE_R | PTE_X) as c_int,
        );

        proc_mapstacks(&kpgtbl);
    }

    kpgtbl
}

pub(crate) unsafe fn kvminit() {
    let pagetable = unsafe { kvmmake() };
    let mut guard = KERNEL_PAGETABLE.lock();
    *guard = Some(pagetable);
}

pub(crate) unsafe fn kvminithart() {
    unsafe { sfence_vma() };

    let satp = {
        let guard = KERNEL_PAGETABLE.lock();
        guard.as_ref().expect("kernel pagetable").make_satp()
    };
    unsafe { w_satp(satp) };

    unsafe { sfence_vma() };
}

unsafe fn freewalk(table: *mut Pte) {
    let mut i = 0usize;
    while i < 512 {
        let pte = unsafe { *table.add(i) };
        if pte & PTE_V != 0 && pte & (PTE_R | PTE_W | PTE_X) == 0 {
            let child = pte2pa(pte) as *mut Pte;
            unsafe { freewalk(child) };
            unsafe { *table.add(i) = 0 };
        } else if pte & PTE_V != 0 {
            fail("freewalk: leaf");
        }
        i += 1;
    }

    unsafe { drop(PhysPage::from_phys(table as u64)) };
}
