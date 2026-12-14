//! Physical page allocator.
//!
//! Allocates and frees whole 4096-byte physical pages using a free list.

use core::ffi::c_void;
use core::ptr::{self, NonNull};

use crate::arch::riscv::PGSIZE as PGSIZE_U64;
use crate::param::PHYSTOP as PHYSTOP_U64;
use crate::string::fill_raw;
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

unsafe fn freerange(start: usize, limit: usize) {
    let mut p = (start + PGSIZE - 1) & !(PGSIZE - 1);

    while p + PGSIZE <= limit {
        unsafe { kfree(p as *mut c_void) };
        p += PGSIZE;
    }
}

/// Initialize the physical page allocator.
#[no_mangle]
pub(crate) unsafe extern "C" fn kinit() {
    // KMEM_LOCK is statically initialized.
    unsafe { freerange(end_addr(), PHYSTOP) };
}

/// Free one 4096-byte physical page.
#[no_mangle]
pub(crate) unsafe extern "C" fn kfree(pa: *mut c_void) {
    let addr = pa as usize;

    if !addr.is_multiple_of(PGSIZE) || addr < end_addr() || addr >= PHYSTOP {
        panic!("kfree");
    }

    // Fill with junk to catch dangling references.
    unsafe { fill_raw(pa.cast::<u8>(), 1, PGSIZE) };

    let r = pa.cast::<Run>();
    let mut freelist = KMEM.lock();
    unsafe {
        (*r).next = freelist.0;
    }
    freelist.0 = r;
}

/// Allocate one 4096-byte physical page.
pub(crate) unsafe fn kalloc() -> Option<NonNull<c_void>> {
    let r = {
        let mut freelist = KMEM.lock();
        let r = freelist.0;
        if !r.is_null() {
            freelist.0 = unsafe { (*r).next };
        }
        r
    };

    if !r.is_null() {
        unsafe { fill_raw(r.cast::<u8>(), 5, PGSIZE) };
    }

    NonNull::new(r.cast::<c_void>())
}
