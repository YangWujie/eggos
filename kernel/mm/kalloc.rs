//! Physical page allocator.
//!
//! Allocates and frees whole 4096-byte physical pages using a free list.
//! Free-list links are stored in the first bytes of free pages and are only
//! traversed while holding `KMEM`; `PhysPage` handles exclusively own allocated
//! pages until ownership is transferred with `into_ptr`/`into_addr`.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::ptr::{self, NonNull};

use crate::arch::riscv::PGSIZE as PGSIZE_U64;
use crate::param::PHYSTOP as PHYSTOP_U64;
use crate::sync::spinlock::SpinLock;

const PGSIZE: usize = PGSIZE_U64 as usize;
const PHYSTOP: usize = PHYSTOP_U64 as usize;

struct Run {
    next: *mut Run,
}

/// A page currently linked into the physical-page free list.
#[derive(Clone, Copy)]
struct FreePage(NonNull<Run>);

impl FreePage {
    #[inline]
    fn from_page(ptr: *mut u8) -> Option<Self> {
        NonNull::new(ptr.cast::<Run>()).map(Self)
    }

    #[inline]
    fn as_page(self) -> *mut u8 {
        self.0.as_ptr().cast::<u8>()
    }

    #[inline]
    fn next(self) -> Option<Self> {
        // SAFETY: `FreePage` always points to a valid free page header.
        unsafe { NonNull::new((*self.0.as_ptr()).next).map(Self) }
    }

    #[inline]
    fn set_next(self, next: Option<Self>) {
        let next = next.map_or(ptr::null_mut(), |page| page.0.as_ptr());
        // SAFETY: `FreePage` always points to a valid free page header.
        unsafe { (*self.0.as_ptr()).next = next };
    }
}

struct Freelist(Option<FreePage>);

// SAFETY: `Freelist` is only accessed while holding `KMEM`; physical page
// addresses are valid across all harts.
unsafe impl Send for Freelist {}

static KMEM: SpinLock<Freelist> = SpinLock::new_with(b"kmem\0", Freelist(None));

extern "C" {
    // First address after the kernel, defined by kernel.ld.
    static end: u8;
}

#[inline]
fn end_addr() -> usize {
    ptr::addr_of!(end) as usize
}

#[inline]
fn validate_page(ptr: *mut u8) {
    let addr = ptr as usize;
    if !addr.is_multiple_of(PGSIZE) || addr < end_addr() || addr >= PHYSTOP {
        panic!("kfree");
    }
}

unsafe fn free_page(ptr: *mut u8) {
    validate_page(ptr);

    // Fill with junk to catch dangling references.
    // SAFETY: `validate_page` checked that `ptr` is a page-aligned address in
    // the physical allocator range, so it covers a full `PGSIZE` page.
    unsafe { core::slice::from_raw_parts_mut(ptr, PGSIZE) }.fill(1);

    let page = FreePage::from_page(ptr).expect("free page");
    let mut freelist = KMEM.lock();
    page.set_next(freelist.0);
    freelist.0 = Some(page);
}

unsafe fn freerange(start: usize, limit: usize) {
    let mut p = (start + PGSIZE - 1) & !(PGSIZE - 1);

    while p + PGSIZE <= limit {
        // SAFETY: `p` is page-aligned and below the `limit` bound within the
        // physical allocator region.
        unsafe { free_page(p as *mut u8) };
        p += PGSIZE;
    }
}

/// Initialize the physical page allocator.
pub(crate) unsafe fn kinit() {
    // KMEM_LOCK is statically initialized.
    // SAFETY: called once during single-hart boot to populate the physical
    // page free list over the kernel end..PHYSTOP range.
    unsafe { freerange(end_addr(), PHYSTOP) };
}

/// An owned 4096-byte physical page.
///
/// Dropping the handle frees the page back to the allocator. Use `into_ptr` or
/// `into_addr` only when ownership is transferred to another owner (for
/// example, a page table mapping or a permanently mapped kernel stack).
pub(crate) struct PhysPage {
    ptr: NonNull<u8>,
}

impl PhysPage {
    /// Allocate one 4096-byte physical page.
    pub(crate) fn alloc() -> Option<Self> {
        let page = {
            let mut freelist = KMEM.lock();
            let page = freelist.0?;
            freelist.0 = page.next();
            page
        };

        let ptr = NonNull::new(page.as_page())?;
        let mut phys = Self { ptr };
        phys.fill(5);
        Some(phys)
    }

    #[inline]
    pub(crate) fn as_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    /// Borrow the full page as a byte slice.
    #[inline]
    pub(crate) fn bytes(&self) -> &[u8] {
        // SAFETY: `PhysPage` owns a page-aligned allocation of `PGSIZE` bytes
        // starting at `self.ptr` for its lifetime.
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), PGSIZE) }
    }

    /// Mutably borrow the full page as a byte slice.
    #[inline]
    pub(crate) fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: `&mut self` uniquely borrows this owned `PGSIZE`-byte page.
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), PGSIZE) }
    }

    #[inline]
    pub(crate) fn addr(&self) -> u64 {
        self.ptr.as_ptr() as u64
    }

    #[inline]
    pub(crate) fn into_ptr(self) -> *mut u8 {
        let ptr = self.ptr.as_ptr();
        core::mem::forget(self);
        ptr
    }

    #[inline]
    pub(crate) fn into_addr(self) -> u64 {
        let addr = self.addr();
        core::mem::forget(self);
        addr
    }

    pub(crate) fn fill(&mut self, value: u8) {
        self.bytes_mut().fill(value);
    }

    pub(crate) fn zero(&mut self) {
        self.fill(0);
    }

    /// Copy a full page from another physical address into this page.
    ///
    /// # Safety
    ///
    /// `src_pa` must be a valid page-aligned physical address of a full page.
    pub(crate) unsafe fn copy_from_phys(&mut self, src_pa: u64) {
        // SAFETY: caller guarantees `src_pa` is a valid full physical page;
        // `self` owns the destination page and `ptr::copy` tolerates overlap.
        unsafe { ptr::copy(src_pa as *const u8, self.as_ptr(), PGSIZE) };
    }

    /// Reconstruct ownership of a physical page previously transferred out of
    /// a `PhysPage` or mapped into a page table.
    ///
    /// # Safety
    ///
    /// The caller must exclusively own the page and must not have another live
    /// `PhysPage` handle for the same address.
    pub(crate) unsafe fn from_phys(addr: u64) -> Self {
        let Some(ptr) = NonNull::new(addr as *mut u8) else {
            panic!("PhysPage::from_phys: null page");
        };
        Self { ptr }
    }
}

impl Drop for PhysPage {
    fn drop(&mut self) {
        // SAFETY: `PhysPage` exclusively owns this page until its final drop.
        unsafe { free_page(self.as_ptr()) };
    }
}
