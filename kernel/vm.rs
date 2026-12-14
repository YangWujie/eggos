//! Virtual memory: Sv39 page tables, user mappings, and user/kernel copies.

use core::arch::asm;
use core::ffi::{c_int, c_void};
use core::ptr::{self, NonNull};

use crate::error::{Errno, KResult};
use crate::kalloc::{kalloc, kfree};
use crate::printk::panic;
use crate::proc::proc_mapstacks;
use crate::string::{copy_raw, fill_raw};

type Pte = u64;
type PageTable = *mut Pte;

const PGSIZE: u64 = 4096;
const MAXVA: u64 = 1 << 38;
const TRAMPOLINE: u64 = MAXVA - PGSIZE;

const KERNBASE: u64 = 0x8000_0000;
const PHYSTOP: u64 = KERNBASE + 128 * 1024 * 1024;
const UART0: u64 = 0x1000_0000;
const VIRTIO0: u64 = 0x1000_1000;
const PLIC: u64 = 0x0c00_0000;

const PTE_V: u64 = 1 << 0;
const PTE_R: u64 = 1 << 1;
const PTE_W: u64 = 1 << 2;
const PTE_X: u64 = 1 << 3;
const PTE_U: u64 = 1 << 4;

const SATP_SV39: u64 = 8 << 60;

static mut KERNEL_PAGETABLE: PageTable = ptr::null_mut();

extern "C" {
    static etext: u8;
    static trampoline: u8;
}

#[inline]
fn pg_round_up(x: u64) -> u64 {
    (x + PGSIZE - 1) & !(PGSIZE - 1)
}

#[inline]
fn pg_round_down(x: u64) -> u64 {
    x & !(PGSIZE - 1)
}

#[inline]
fn pa2pte(pa: u64) -> u64 {
    (pa >> 12) << 10
}

#[inline]
fn pte2pa(pte: u64) -> u64 {
    (pte >> 10) << 12
}

#[inline]
fn pte_flags(pte: u64) -> u64 {
    pte & 0x3ff
}

#[inline]
fn px(level: u32, va: u64) -> usize {
    ((va >> (12 + 9 * level)) & 0x1ff) as usize
}

unsafe fn fail(msg: &'static core::ffi::CStr) -> ! {
    unsafe { panic(msg.as_ptr()) }
}

#[inline]
unsafe fn sfence_vma() {
    unsafe { asm!("sfence.vma zero, zero", options(nostack)) };
}

#[inline]
unsafe fn w_satp(x: u64) {
    unsafe { asm!("csrw satp, {}", in(reg) x, options(nostack)) };
}

unsafe fn kvmmake() -> PageTable {
    let Some(kpgtbl) = (unsafe { kalloc() }).map(|p| p.cast::<Pte>()) else {
        unsafe { fail(c"kvmmake") };
    };
    let kpgtbl = kpgtbl.as_ptr();
    unsafe { fill_raw(kpgtbl.cast::<u8>(), 0, PGSIZE as usize) };

    unsafe {
        kvmmap(kpgtbl, UART0, UART0, PGSIZE, (PTE_R | PTE_W) as c_int);
        kvmmap(kpgtbl, VIRTIO0, VIRTIO0, PGSIZE, (PTE_R | PTE_W) as c_int);
        kvmmap(kpgtbl, PLIC, PLIC, 0x400_0000, (PTE_R | PTE_W) as c_int);

        let etext_addr = ptr::addr_of!(etext) as u64;
        kvmmap(
            kpgtbl,
            KERNBASE,
            KERNBASE,
            etext_addr - KERNBASE,
            (PTE_R | PTE_X) as c_int,
        );
        kvmmap(
            kpgtbl,
            etext_addr,
            etext_addr,
            PHYSTOP - etext_addr,
            (PTE_R | PTE_W) as c_int,
        );

        let trampoline_addr = ptr::addr_of!(trampoline) as u64;
        kvmmap(
            kpgtbl,
            TRAMPOLINE,
            trampoline_addr,
            PGSIZE,
            (PTE_R | PTE_X) as c_int,
        );

        proc_mapstacks(kpgtbl);
    }

    kpgtbl
}

#[no_mangle]
pub(crate) unsafe extern "C" fn kvmmap(kpgtbl: PageTable, va: u64, pa: u64, sz: u64, perm: c_int) {
    if unsafe { mappages(kpgtbl, va, sz, pa, perm) } != 0 {
        unsafe { fail(c"kvmmap") };
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn kvminit() {
    unsafe { KERNEL_PAGETABLE = kvmmake() };
}

#[no_mangle]
pub(crate) unsafe extern "C" fn kvminithart() {
    unsafe { sfence_vma() };

    let pa = unsafe { KERNEL_PAGETABLE } as u64;
    unsafe { w_satp(SATP_SV39 | (pa >> 12)) };

    unsafe { sfence_vma() };
}

pub(crate) unsafe fn walk(pagetable: PageTable, va: u64, alloc: c_int) -> Option<NonNull<Pte>> {
    if va >= MAXVA {
        unsafe { fail(c"walk") };
    }

    let mut table = pagetable;
    let mut level = 2u32;
    while level > 0 {
        let pte = unsafe { table.add(px(level, va)) };

        if unsafe { *pte } & PTE_V != 0 {
            table = pte2pa(unsafe { *pte }) as PageTable;
        } else {
            if alloc == 0 {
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

#[no_mangle]
pub(crate) unsafe extern "C" fn walkaddr(pagetable: PageTable, va: u64) -> u64 {
    if va >= MAXVA {
        return 0;
    }

    let Some(pte) = (unsafe { walk(pagetable, va, 0) }) else {
        return 0;
    };
    let value = unsafe { *pte.as_ptr() };
    if value & PTE_V == 0 || value & PTE_U == 0 {
        return 0;
    }
    pte2pa(value)
}

#[no_mangle]
pub(crate) unsafe extern "C" fn mappages(
    pagetable: PageTable,
    va: u64,
    size: u64,
    pa: u64,
    perm: c_int,
) -> c_int {
    if !va.is_multiple_of(PGSIZE) {
        unsafe { fail(c"mappages: va not aligned") };
    }
    if !size.is_multiple_of(PGSIZE) {
        unsafe { fail(c"mappages: size not aligned") };
    }
    if size == 0 {
        unsafe { fail(c"mappages: size") };
    }

    let mut a = va;
    let mut pa = pa;
    let last = va + size - PGSIZE;

    loop {
        let Some(pte) = (unsafe { walk(pagetable, a, 1) }) else {
            return -1;
        };
        let pte = pte.as_ptr();
        if unsafe { *pte } & PTE_V != 0 {
            unsafe { fail(c"mappages: remap") };
        }
        unsafe { *pte = pa2pte(pa) | perm as u64 | PTE_V };

        if a == last {
            break;
        }
        a += PGSIZE;
        pa += PGSIZE;
    }

    0
}

#[no_mangle]
pub(crate) unsafe extern "C" fn uvmcreate() -> PageTable {
    let Some(pagetable) = (unsafe { kalloc() }).map(|p| p.cast::<Pte>()) else {
        return ptr::null_mut();
    };
    let pagetable = pagetable.as_ptr();
    unsafe { fill_raw(pagetable.cast::<u8>(), 0, PGSIZE as usize) };
    pagetable
}

#[no_mangle]
pub(crate) unsafe extern "C" fn uvmunmap(
    pagetable: PageTable,
    va: u64,
    npages: u64,
    do_free: c_int,
) {
    if !va.is_multiple_of(PGSIZE) {
        unsafe { fail(c"uvmunmap: not aligned") };
    }

    let mut a = va;
    let limit = va + npages * PGSIZE;
    while a < limit {
        let Some(pte) = (unsafe { walk(pagetable, a, 0) }) else {
            a += PGSIZE;
            continue;
        };
        let pte = pte.as_ptr();
        if unsafe { *pte } & PTE_V == 0 {
            a += PGSIZE;
            continue;
        }

        if do_free != 0 {
            let pa = pte2pa(unsafe { *pte });
            unsafe { kfree(pa as *mut c_void) };
        }
        unsafe { *pte = 0 };

        a += PGSIZE;
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn uvmalloc(
    pagetable: PageTable,
    oldsz: u64,
    newsz: u64,
    xperm: c_int,
) -> u64 {
    if newsz < oldsz {
        return oldsz;
    }

    let oldsz = pg_round_up(oldsz);
    let mut a = oldsz;

    while a < newsz {
        let Some(mem) = (unsafe { kalloc() }).map(|p| p.cast::<u8>()) else {
            unsafe { uvmdealloc(pagetable, a, oldsz) };
            return 0;
        };
        let mem = mem.as_ptr();

        unsafe { fill_raw(mem, 0, PGSIZE as usize) };

        if unsafe {
            mappages(
                pagetable,
                a,
                PGSIZE,
                mem as u64,
                (PTE_R | PTE_U | xperm as u64) as c_int,
            )
        } != 0
        {
            unsafe { kfree(mem.cast::<c_void>()) };
            unsafe { uvmdealloc(pagetable, a, oldsz) };
            return 0;
        }

        a += PGSIZE;
    }

    newsz
}

#[no_mangle]
pub(crate) unsafe extern "C" fn uvmdealloc(pagetable: PageTable, oldsz: u64, newsz: u64) -> u64 {
    if newsz >= oldsz {
        return oldsz;
    }

    let new_up = pg_round_up(newsz);
    let old_up = pg_round_up(oldsz);
    if new_up < old_up {
        let npages = (old_up - new_up) / PGSIZE;
        unsafe { uvmunmap(pagetable, new_up, npages, 1) };
    }

    newsz
}

unsafe fn freewalk(pagetable: PageTable) {
    let mut i = 0usize;
    while i < 512 {
        let pte = unsafe { *pagetable.add(i) };
        if pte & PTE_V != 0 && pte & (PTE_R | PTE_W | PTE_X) == 0 {
            let child = pte2pa(pte) as PageTable;
            unsafe { freewalk(child) };
            unsafe { *pagetable.add(i) = 0 };
        } else if pte & PTE_V != 0 {
            unsafe { fail(c"freewalk: leaf") };
        }
        i += 1;
    }

    unsafe { kfree(pagetable.cast::<c_void>()) };
}

#[no_mangle]
pub(crate) unsafe extern "C" fn uvmfree(pagetable: PageTable, sz: u64) {
    if sz > 0 {
        unsafe { uvmunmap(pagetable, 0, pg_round_up(sz) / PGSIZE, 1) };
    }
    unsafe { freewalk(pagetable) };
}

#[no_mangle]
pub(crate) unsafe extern "C" fn uvmcopy(old: PageTable, new: PageTable, sz: u64) -> c_int {
    let mut i = 0u64;

    while i < sz {
        let Some(pte) = (unsafe { walk(old, i, 0) }) else {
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
            unsafe { uvmunmap(new, 0, i / PGSIZE, 1) };
            return -1;
        };
        let mem = mem.as_ptr();

        unsafe { copy_raw(mem, pa as *const u8, PGSIZE as usize) };

        if unsafe { mappages(new, i, PGSIZE, mem as u64, flags as c_int) } != 0 {
            unsafe { kfree(mem.cast::<c_void>()) };
            unsafe { uvmunmap(new, 0, i / PGSIZE, 1) };
            return -1;
        }

        i += PGSIZE;
    }

    0
}

#[no_mangle]
pub(crate) unsafe extern "C" fn uvmclear(pagetable: PageTable, va: u64) {
    let Some(pte) = (unsafe { walk(pagetable, va, 0) }) else {
        unsafe { fail(c"uvmclear") };
    };
    let pte = pte.as_ptr();
    unsafe { *pte &= !PTE_U };
}

pub(crate) unsafe fn copyout(
    pagetable: PageTable,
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

        let mut pa0 = unsafe { walkaddr(pagetable, va0) };
        if pa0 == 0 {
            pa0 = unsafe { vmfault(pagetable, psz, va0, 0) };
            if pa0 == 0 {
                return Err(Errno::Fault);
            }
        }

        let Some(pte) = (unsafe { walk(pagetable, va0, 0) }) else {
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
    pagetable: PageTable,
    psz: u64,
    dst: *mut u8,
    mut srcva: u64,
    mut len: u64,
) -> KResult<()> {
    let mut dst = dst;

    while len > 0 {
        let va0 = pg_round_down(srcva);
        let mut pa0 = unsafe { walkaddr(pagetable, va0) };
        if pa0 == 0 {
            pa0 = unsafe { vmfault(pagetable, psz, va0, 1) };
            if pa0 == 0 {
                return Err(Errno::Fault);
            }
        }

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
    pagetable: PageTable,
    psz: u64,
    dst: *mut u8,
    mut srcva: u64,
    mut max: u64,
) -> KResult<()> {
    let mut dst = dst;
    let mut got_null = false;

    while !got_null && max > 0 {
        let va0 = pg_round_down(srcva);
        let mut pa0 = unsafe { walkaddr(pagetable, va0) };
        if pa0 == 0 {
            pa0 = unsafe { vmfault(pagetable, psz, va0, 1) };
            if pa0 == 0 {
                return Err(Errno::Fault);
            }
        }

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

#[no_mangle]
pub(crate) unsafe extern "C" fn vmfault(
    pagetable: PageTable,
    psz: u64,
    va: u64,
    _read: c_int,
) -> u64 {
    if va >= psz {
        return 0;
    }

    let va = pg_round_down(va);
    if unsafe { ismapped(pagetable, va) } != 0 {
        return 0;
    }

    let Some(mem) = (unsafe { kalloc() }).map(|p| p.cast::<u8>()) else {
        return 0;
    };
    let mem = mem.as_ptr();

    unsafe { fill_raw(mem, 0, PGSIZE as usize) };

    if unsafe {
        mappages(
            pagetable,
            va,
            PGSIZE,
            mem as u64,
            (PTE_W | PTE_U | PTE_R) as c_int,
        )
    } != 0
    {
        unsafe { kfree(mem.cast::<c_void>()) };
        return 0;
    }

    mem as u64
}

#[no_mangle]
pub(crate) unsafe extern "C" fn ismapped(pagetable: PageTable, va: u64) -> c_int {
    let Some(pte) = (unsafe { walk(pagetable, va, 0) }) else {
        return 0;
    };
    if unsafe { *pte.as_ptr() } & PTE_V != 0 {
        1
    } else {
        0
    }
}
