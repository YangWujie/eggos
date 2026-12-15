//! Virtual memory: Sv39 page tables, user mappings, and user/kernel copies.

use core::ffi::{c_int, c_void};
use core::ptr::{self, NonNull};

use crate::arch::riscv::{
    pa2pte, pg_round_down, pg_round_up, pte2pa, pte_flags, px, sfence_vma, w_satp, MAXVA, PGSIZE,
    PTE_R, PTE_U, PTE_V, PTE_W, PTE_X,
};
use crate::error::{Errno, KResult};
use crate::mm::kalloc::{kalloc, kfree};
use crate::param::{KERNBASE, PHYSTOP, PLIC, TRAMPOLINE, UART0, VIRTIO0};
use crate::proc::process::proc_mapstacks;
use crate::string::{copy_raw, fill_raw};
use crate::sync::spinlock::SpinLock;

type Pte = u64;

/// A typed handle to an Sv39 page-table root page.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct PageTable {
    root: NonNull<Pte>,
}

// SAFETY: page-table roots are physical kernel addresses valid across harts;
// mutation through a handle is serialized by the owning process or by the
// single-hart boot initialization path.
unsafe impl Send for PageTable {}

impl PageTable {
    pub(crate) unsafe fn create() -> Option<Self> {
        let root = (unsafe { kalloc() }).map(|p| p.cast::<Pte>())?;
        unsafe { fill_raw(root.as_ptr().cast::<u8>(), 0, PGSIZE as usize) };
        Some(Self { root })
    }

    #[inline]
    fn root(&self) -> *mut Pte {
        self.root.as_ptr()
    }

    #[inline]
    pub(crate) fn make_satp(&self) -> u64 {
        crate::arch::riscv::make_satp(self.root())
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
                let child = (unsafe { kalloc() }).map(|p| p.cast::<Pte>())?;
                let child = child.as_ptr();
                unsafe { fill_raw(child.cast::<u8>(), 0, PGSIZE as usize) };
                unsafe { *pte = pa2pte(child as u64) | PTE_V };
                table = child;
            }

            level -= 1;
        }

        NonNull::new(unsafe { table.add(px(0, va)) })
    }

    pub(crate) unsafe fn walkaddr(&self, va: u64) -> Option<u64> {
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

    pub(crate) unsafe fn map(&self, va: u64, pa: u64, size: u64, perm: c_int) -> KResult<()> {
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

    pub(crate) unsafe fn uvmunmap(&self, va: u64, npages: u64, do_free: bool) {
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
                unsafe { kfree(pa as *mut c_void) };
            }
            unsafe { *pte = 0 };

            a += PGSIZE;
        }
    }

    pub(crate) unsafe fn uvmalloc(&self, oldsz: u64, newsz: u64, xperm: c_int) -> KResult<u64> {
        if newsz < oldsz {
            return Ok(oldsz);
        }

        let oldsz = pg_round_up(oldsz);
        let mut a = oldsz;

        while a < newsz {
            let Some(mem) = (unsafe { kalloc() }).map(|p| p.cast::<u8>()) else {
                unsafe { self.uvmdealloc(a, oldsz) };
                return Err(Errno::NoMem);
            };
            let mem = mem.as_ptr();

            unsafe { fill_raw(mem, 0, PGSIZE as usize) };

            if unsafe {
                self.map(
                    a,
                    mem as u64,
                    PGSIZE,
                    (PTE_R | PTE_U | xperm as u64) as c_int,
                )
            }
            .is_err()
            {
                unsafe { kfree(mem.cast::<c_void>()) };
                unsafe { self.uvmdealloc(a, oldsz) };
                return Err(Errno::NoMem);
            }

            a += PGSIZE;
        }

        Ok(newsz)
    }

    pub(crate) unsafe fn uvmdealloc(&self, oldsz: u64, newsz: u64) -> u64 {
        if newsz >= oldsz {
            return oldsz;
        }

        let new_up = pg_round_up(newsz);
        let old_up = pg_round_up(oldsz);
        if new_up < old_up {
            let npages = (old_up - new_up) / PGSIZE;
            unsafe { self.uvmunmap(new_up, npages, true) };
        }

        newsz
    }

    pub(crate) unsafe fn uvmfree(&self, sz: u64) {
        if sz > 0 {
            unsafe { self.uvmunmap(0, pg_round_up(sz) / PGSIZE, true) };
        }
        unsafe { freewalk(self.root()) };
    }

    pub(crate) unsafe fn uvmcopy(&self, new: PageTable, sz: u64) -> KResult<()> {
        let mut i = 0u64;

        while i < sz {
            let Some(pte) = (unsafe { self.walk(i, false) }) else {
                i += PGSIZE;
                continue;
            };
            let pte = pte.as_ptr();
            if unsafe { *pte } & PTE_V == 0 {
                i += PGSIZE;
                continue;
            }

            let pa = pte2pa(unsafe { *pte });
            let flags = pte_flags(unsafe { *pte });
            let Some(mem) = (unsafe { kalloc() }).map(|p| p.cast::<u8>()) else {
                unsafe { new.uvmunmap(0, i / PGSIZE, true) };
                return Err(Errno::NoMem);
            };
            let mem = mem.as_ptr();

            unsafe { copy_raw(mem, pa as *const u8, PGSIZE as usize) };

            if unsafe { new.map(i, mem as u64, PGSIZE, flags as c_int) }.is_err() {
                unsafe { kfree(mem.cast::<c_void>()) };
                unsafe { new.uvmunmap(0, i / PGSIZE, true) };
                return Err(Errno::NoMem);
            }

            i += PGSIZE;
        }

        Ok(())
    }

    pub(crate) unsafe fn uvmclear(&self, va: u64) {
        let Some(pte) = (unsafe { self.walk(va, false) }) else {
            fail("uvmclear");
        };
        let pte = pte.as_ptr();
        unsafe { *pte &= !PTE_U };
    }

    pub(crate) unsafe fn copyout(
        &self,
        psz: u64,
        mut dstva: u64,
        src: *const u8,
        mut len: u64,
    ) -> KResult<()> {
        let mut src = src;

        while len > 0 {
            let va0 = pg_round_down(dstva);
            if va0 >= MAXVA {
                return Err(Errno::Fault);
            }

            let pa0 = match unsafe { self.walkaddr(va0) } {
                Some(pa) => pa,
                None => match unsafe { self.vmfault(psz, va0, false) } {
                    Some(pa) => pa,
                    None => return Err(Errno::Fault),
                },
            };

            let Some(pte) = (unsafe { self.walk(va0, false) }) else {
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

            unsafe { copy_raw((pa0 + (dstva - va0)) as *mut u8, src, n as usize) };

            len -= n;
            src = unsafe { src.add(n as usize) };
            dstva = va0 + PGSIZE;
        }

        Ok(())
    }

    pub(crate) unsafe fn copyin(
        &self,
        psz: u64,
        dst: *mut u8,
        mut srcva: u64,
        mut len: u64,
    ) -> KResult<()> {
        let mut dst = dst;

        while len > 0 {
            let va0 = pg_round_down(srcva);
            let pa0 = match unsafe { self.walkaddr(va0) } {
                Some(pa) => pa,
                None => match unsafe { self.vmfault(psz, va0, true) } {
                    Some(pa) => pa,
                    None => return Err(Errno::Fault),
                },
            };

            let mut n = PGSIZE - (srcva - va0);
            if n > len {
                n = len;
            }

            unsafe { copy_raw(dst, (pa0 + (srcva - va0)) as *const u8, n as usize) };

            len -= n;
            dst = unsafe { dst.add(n as usize) };
            srcva = va0 + PGSIZE;
        }

        Ok(())
    }

    pub(crate) unsafe fn copyinstr(
        &self,
        psz: u64,
        dst: *mut u8,
        mut srcva: u64,
        mut max: u64,
    ) -> KResult<()> {
        let mut dst = dst;
        let mut got_null = false;

        while !got_null && max > 0 {
            let va0 = pg_round_down(srcva);
            let pa0 = match unsafe { self.walkaddr(va0) } {
                Some(pa) => pa,
                None => match unsafe { self.vmfault(psz, va0, true) } {
                    Some(pa) => pa,
                    None => return Err(Errno::Fault),
                },
            };

            let mut n = PGSIZE - (srcva - va0);
            if n > max {
                n = max;
            }

            let mut p = (pa0 + (srcva - va0)) as *const u8;
            while n > 0 {
                let c = unsafe { *p };
                if c == 0 {
                    unsafe { *dst = 0 };
                    got_null = true;
                    break;
                }
                unsafe { *dst = c };
                n -= 1;
                max -= 1;
                p = unsafe { p.add(1) };
                dst = unsafe { dst.add(1) };
            }

            srcva = va0 + PGSIZE;
        }

        if got_null {
            Ok(())
        } else {
            Err(Errno::Fault)
        }
    }

    pub(crate) unsafe fn vmfault(&self, psz: u64, va: u64, _read: bool) -> Option<u64> {
        if va >= psz {
            return None;
        }

        let va = pg_round_down(va);
        if unsafe { self.ismapped(va) } {
            return None;
        }

        let mem = (unsafe { kalloc() }).map(|p| p.cast::<u8>())?;
        let mem = mem.as_ptr();

        unsafe { fill_raw(mem, 0, PGSIZE as usize) };

        if unsafe { self.map(va, mem as u64, PGSIZE, (PTE_W | PTE_U | PTE_R) as c_int) }.is_err() {
            unsafe { kfree(mem.cast::<c_void>()) };
            return None;
        }

        Some(mem as u64)
    }

    pub(crate) unsafe fn ismapped(&self, va: u64) -> bool {
        let Some(pte) = (unsafe { self.walk(va, false) }) else {
            return false;
        };
        (unsafe { *pte.as_ptr() }) & PTE_V != 0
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

        proc_mapstacks(kpgtbl);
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

    let pagetable = (*KERNEL_PAGETABLE.lock()).expect("kernel pagetable");
    unsafe { w_satp(pagetable.make_satp()) };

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

    unsafe { kfree(table.cast::<c_void>()) };
}
