//! Physical page allocator.
//!
//! Allocates and frees whole 4096-byte physical pages using a free list.

use core::ptr::{self, NonNull};

use crate::arch::riscv::PGSIZE as PGSIZE_U64;
use crate::param::PHYSTOP as PHYSTOP_U64;
use crate::string::{copy_raw, fill_raw};
use crate::sync::spinlock::SpinLock;

const PGSIZE: usize = PGSIZE_U64 as usize;
const PHYSTOP: usize = PHYSTOP_U64 as usize;

struct Run {
    next: *mut Run,
}

struct Freelist(*mut Run);

// SAFETY: `Freelist` is only accessed while holding `KMEM`; physical page
// addresses are valid across all harts.
unsafe impl Send for Freelist {}

static KMEM: SpinLock<Freelist> = SpinLock::new_with(b"kmem\0", Freelist(ptr::null_mut()));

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
    unsafe { fill_raw(ptr, 1, PGSIZE) };

    let r = ptr.cast::<Run>();
    let mut freelist = KMEM.lock();
    unsafe {
        (*r).next = freelist.0;
    }
    freelist.0 = r;
}

unsafe fn freerange(start: usize, limit: usize) {
    let mut p = (start + PGSIZE - 1) & !(PGSIZE - 1);

    while p + PGSIZE <= limit {
        unsafe { free_page(p as *mut u8) };
        p += PGSIZE;
    }
}

/// Initialize the physical page allocator.
pub(crate) unsafe fn kinit() {
    // KMEM_LOCK is statically initialized.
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
        let r = {
            let mut freelist = KMEM.lock();
            let r = freelist.0;
            if !r.is_null() {
                freelist.0 = unsafe { (*r).next };
            }
            r
        };

        let ptr = NonNull::new(r.cast::<u8>())?;
        unsafe { fill_raw(ptr.as_ptr(), 5, PGSIZE) };
        Some(Self { ptr })
    }

    #[inline]
    pub(crate) fn as_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    /// Borrow the full page as a byte slice.
    #[inline]
    pub(crate) fn bytes(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), PGSIZE) }
    }

    /// Mutably borrow the full page as a byte slice.
    #[inline]
    pub(crate) fn bytes_mut(&mut self) -> &mut [u8] {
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
        unsafe { fill_raw(self.as_ptr(), value, PGSIZE) };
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
        unsafe { copy_raw(self.as_ptr(), src_pa as *const u8, PGSIZE) };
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
        unsafe { free_page(self.as_ptr()) };
    }
}
