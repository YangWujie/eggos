//! Sv39 page tables and kernel virtual-memory mapping.
//!
//! `PageTable` exclusively owns a page-aligned physical root page and every
//! page-table page reachable from it. While Rust accesses a user page table,
//! the kernel page table is active on the current hart, so hardware is not
//! walking the user table concurrently. The fixed kernel page table is built
//! before other harts start and is only read for `satp` installation afterward.

use core::ptr::{self, NonNull};

use crate::arch::riscv::{
    pa2pte, pte2pa, pte_flags, px, sfence_vma, w_satp, MAXVA, PGSIZE, PTE_R, PTE_U, PTE_V, PTE_W,
    PTE_X,
};
use crate::error::{Errno, KResult};
use crate::mm::kalloc::PhysPage;
use crate::param::{kstack, KERNBASE, NPROC, PHYSTOP, PLIC, TRAMPOLINE, UART0, VIRTIO0};
use crate::sync::once::OnceInit;

pub(super) type Pte = u64;

/// Access permissions for a leaf mapping.
///
/// Validity and user/supervisor bits are added internally by `PageTable::map`.
#[derive(Clone, Copy)]
pub(crate) struct PtePerm(u64);

impl PtePerm {
    pub(crate) const NONE: Self = Self(0);
    pub(crate) const R: Self = Self(PTE_R);
    pub(crate) const W: Self = Self(PTE_W);
    pub(crate) const X: Self = Self(PTE_X);

    #[inline]
    pub(crate) const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    fn bits(self) -> u64 {
        self.0
    }

    #[inline]
    pub(super) const fn from_flags(flags: u64) -> Self {
        Self(pte_flags(flags) & (PTE_R | PTE_W | PTE_X))
    }
}

fn fail(msg: &'static str) -> ! {
    panic!("{}", msg);
}

/// A move-only handle to an Sv39 page-table root page.
pub(super) struct PageTable {
    root: NonNull<Pte>,
}

// SAFETY: page-table roots are physical kernel addresses valid across harts;
// mutation through a handle is serialized by the owning process or by the
// single-hart boot initialization path.
unsafe impl Send for PageTable {}

// SAFETY: shared access only exposes read-only lookup and satp computation;
// mutation requires `&mut self`. The fixed kernel table is shared through
// `OnceInit` after boot and is no longer mutated.
unsafe impl Sync for PageTable {}

impl PageTable {
    pub(super) fn create() -> Option<Self> {
        let mut root = PhysPage::alloc()?;
        root.zero();
        let root = NonNull::new(root.into_ptr().cast::<Pte>()).expect("page-table root");
        Some(Self { root })
    }

    #[inline]
    pub(super) fn make_satp(&self) -> u64 {
        crate::arch::riscv::make_satp(self.root)
    }

    /// Look up the leaf PTE slot for `va` without allocating.
    ///
    /// Returns `None` if an intermediate page-table level is absent. The leaf
    /// entry itself is returned even when its `PTE_V` bit is clear.
    pub(super) fn lookup(&self, va: u64) -> Option<&Pte> {
        if va >= MAXVA {
            return None;
        }

        let mut table = self.root.as_ptr();
        let mut level = 2u32;
        while level > 0 {
            // SAFETY: PageTable owns a valid page-aligned tree; level and va
            // keep `px` within this PTE page, and `&self` excludes mutation.
            let pte = unsafe { &*table.add(px(level, va)) };
            if *pte & PTE_V == 0 {
                return None;
            }
            table = pte2pa(*pte) as *mut Pte;
            level -= 1;
        }

        // SAFETY: the leaf slot is within the owned page-table tree and
        // `&self` keeps the table valid for the returned borrow.
        Some(unsafe { &*table.add(px(0, va)) })
    }

    /// Look up the leaf PTE slot for `va` without allocating.
    pub(super) fn lookup_mut(&mut self, va: u64) -> Option<&mut Pte> {
        self.walk_mut(va, false)
    }

    fn walk_mut(&mut self, va: u64, alloc: bool) -> Option<&mut Pte> {
        if va >= MAXVA {
            fail("walk");
        }

        let mut table = self.root.as_ptr();
        let mut level = 2u32;
        while level > 0 {
            // SAFETY: PageTable uniquely owns this page-table tree (`&mut self`)
            // and `px(level, va)` indexes an in-bounds entry within the page.
            let pte = unsafe { table.add(px(level, va)) };
            // SAFETY: the slot belongs to the owned table page and is aligned
            // for a u64 read.
            let value = unsafe { *pte };
            if value & PTE_V != 0 {
                table = pte2pa(value) as *mut Pte;
            } else {
                if !alloc {
                    return None;
                }
                let mut child = PhysPage::alloc()?;
                child.zero();
                let child = child.into_ptr().cast::<Pte>();
                // SAFETY: the PTE slot belongs to the owned table and the
                // freshly allocated child page is transferred into the tree.
                unsafe { *pte = pa2pte(child as u64) | PTE_V };
                table = child;
            }
            level -= 1;
        }

        // SAFETY: the leaf slot is within the owned page-table tree and the
        // returned borrow is tied to `&mut self`.
        Some(unsafe { &mut *table.add(px(0, va)) })
    }

    pub(super) unsafe fn map(
        &mut self,
        va: u64,
        pa: u64,
        size: u64,
        perm: PtePerm,
        user: bool,
    ) -> KResult<()> {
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
            let Some(pte) = self.walk_mut(a, true) else {
                return Err(Errno::NoMem);
            };
            if *pte & PTE_V != 0 {
                fail("mappages: remap");
            }
            let mut bits = perm.bits() | PTE_V;
            if user {
                bits |= PTE_U;
            }
            *pte = pa2pte(pa) | bits;

            if a == last {
                break;
            }
            a += PGSIZE;
            pa += PGSIZE;
        }

        Ok(())
    }

    /// Map physical memory into the kernel page table during boot.
    ///
    /// # Safety
    ///
    /// Must only be called on the fresh kernel page table during single-hart
    /// boot before other harts or processes can access the mapping.
    unsafe fn kvmmap(&mut self, va: u64, pa: u64, size: u64, perm: PtePerm) {
        // SAFETY: kvmmap is called on a valid owned kernel page table during initialization.
        if unsafe { self.map(va, pa, size, perm, false) }.is_err() {
            fail("kvmmap");
        }
    }

    pub(super) unsafe fn uvmunmap(&mut self, va: u64, npages: u64, do_free: bool) {
        if !va.is_multiple_of(PGSIZE) {
            fail("uvmunmap: not aligned");
        }

        let mut a = va;
        let limit = va + npages * PGSIZE;
        while a < limit {
            let Some(pte) = self.lookup_mut(a) else {
                a += PGSIZE;
                continue;
            };
            if *pte & PTE_V == 0 {
                a += PGSIZE;
                continue;
            }

            if do_free {
                let pa = pte2pa(*pte);
                // SAFETY: do_free transfers ownership of the page mapped by
                // this PTE to a PhysPage drop.
                unsafe { drop(PhysPage::from_phys(pa)) };
            }
            *pte = 0;

            a += PGSIZE;
        }
    }
}

impl Drop for PageTable {
    fn drop(&mut self) {
        // SAFETY: PageTable exclusively owns its page-table tree; every leaf
        // mapping must have been cleared before the tree is dropped.
        unsafe { freewalk(self.root.as_ptr()) };
    }
}

static KERNEL_PAGETABLE: OnceInit<PageTable> = OnceInit::new();

extern "C" {
    static etext: u8;
    static trampoline: u8;
}

unsafe fn proc_mapstacks(kpgtbl: &mut PageTable) {
    let mut i = 0usize;
    while i < NPROC {
        let Some(page) = PhysPage::alloc() else {
            panic!("kalloc");
        };
        // SAFETY: kernel boot maps each freshly allocated kernel stack page into the kernel page table.
        unsafe {
            kpgtbl.kvmmap(
                kstack(i),
                page.into_addr(),
                PGSIZE,
                PtePerm::R.union(PtePerm::W),
            );
        }
        i += 1;
    }
}

unsafe fn kvmmake() -> PageTable {
    let mut kpgtbl = PageTable::create().unwrap_or_else(|| fail("kvmmake"));

    // SAFETY: boot initialization maps identity, device, and kernel-stack regions into the fresh kernel table.
    unsafe {
        kpgtbl.kvmmap(
            UART0 as u64,
            UART0 as u64,
            PGSIZE,
            PtePerm::R.union(PtePerm::W),
        );
        kpgtbl.kvmmap(
            VIRTIO0 as u64,
            VIRTIO0 as u64,
            PGSIZE,
            PtePerm::R.union(PtePerm::W),
        );
        kpgtbl.kvmmap(
            PLIC as u64,
            PLIC as u64,
            0x400_0000,
            PtePerm::R.union(PtePerm::W),
        );

        let etext_addr = ptr::addr_of!(etext) as u64;
        kpgtbl.kvmmap(
            KERNBASE,
            KERNBASE,
            etext_addr - KERNBASE,
            PtePerm::R.union(PtePerm::X),
        );
        kpgtbl.kvmmap(
            etext_addr,
            etext_addr,
            PHYSTOP - etext_addr,
            PtePerm::R.union(PtePerm::W),
        );

        let trampoline_addr = ptr::addr_of!(trampoline) as u64;
        kpgtbl.kvmmap(
            TRAMPOLINE,
            trampoline_addr,
            PGSIZE,
            PtePerm::R.union(PtePerm::X),
        );

        proc_mapstacks(&mut kpgtbl);
    }

    kpgtbl
}

pub(crate) unsafe fn kvminit() {
    // SAFETY: kvminit runs once during single-hart boot and publishes the new
    // kernel page table before other harts start.
    let pagetable = unsafe { kvmmake() };
    // SAFETY: kvminit runs during single-hart boot before other harts start.
    unsafe { KERNEL_PAGETABLE.init(pagetable) };
}

pub(crate) unsafe fn kvminithart() {
    // SAFETY: flush stale translations before installing the kernel satp on this hart.
    unsafe { sfence_vma() };

    let satp = KERNEL_PAGETABLE.get().make_satp();
    // SAFETY: installs the kernel satp during boot before this hart runs processes.
    unsafe { w_satp(satp) };

    // SAFETY: flushes translations after switching to the kernel page table.
    unsafe { sfence_vma() };
}

unsafe fn freewalk(table: *mut Pte) {
    let mut i = 0usize;
    while i < 512 {
        // SAFETY: freewalk traverses page-table pages owned by the table being destroyed.
        let pte = unsafe { *table.add(i) };
        if pte & PTE_V != 0 && pte & (PTE_R | PTE_W | PTE_X) == 0 {
            let child = pte2pa(pte) as *mut Pte;
            // SAFETY: the child pointer is an owned non-leaf page-table page.
            unsafe { freewalk(child) };
            // SAFETY: the PTE slot is writable while recursively freeing the owned table.
            unsafe { *table.add(i) = 0 };
        } else if pte & PTE_V != 0 {
            fail("freewalk: leaf");
        }
        i += 1;
    }

    // SAFETY: freewalk transfers the final root page ownership to PhysPage drop.
    unsafe { drop(PhysPage::from_phys(table as u64)) };
}
