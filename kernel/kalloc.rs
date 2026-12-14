//! Physical page allocator.
//!
//! Allocates and frees whole 4096-byte physical pages using a free list.

use core::ffi::{c_char, c_void};
use core::ptr::{self, NonNull};

use crate::printk::panic;
use crate::spinlock::SpinLock;
use crate::string::fill_raw;

const PGSIZE: usize = 4096;
const KERNBASE: usize = 0x8000_0000;
const PHYSTOP: usize = KERNBASE + 128 * 1024 * 1024;

#[repr(C)]
struct Run {
    next: *mut Run,
}

static KMEM_LOCK: SpinLock = SpinLock::new(b"kmem\0");
static mut FREELIST: *mut Run = ptr::null_mut();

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
pub unsafe extern "C" fn kinit() {
    // KMEM_LOCK is statically initialized.
    unsafe { freerange(end_addr(), PHYSTOP) };
}

/// Free one 4096-byte physical page.
#[no_mangle]
pub unsafe extern "C" fn kfree(pa: *mut c_void) {
    let addr = pa as usize;

    if addr % PGSIZE != 0 || addr < end_addr() || addr >= PHYSTOP {
        unsafe { panic(b"kfree\0".as_ptr() as *const c_char) };
    }

    // Fill with junk to catch dangling references.
    unsafe { fill_raw(pa.cast::<u8>(), 1, PGSIZE) };

    let r = pa.cast::<Run>();
    let _guard = KMEM_LOCK.lock();
    unsafe {
        (*r).next = FREELIST;
        FREELIST = r;
    }
}

/// Allocate one 4096-byte physical page, or return null if none are free.
#[no_mangle]
pub unsafe extern "C" fn kalloc() -> *mut c_void {
    let r = {
        let _guard = KMEM_LOCK.lock();
        let r = unsafe { FREELIST };
        if !r.is_null() {
            unsafe { FREELIST = (*r).next };
        }
        r
    };

    if !r.is_null() {
        unsafe { fill_raw(r.cast::<u8>(), 5, PGSIZE) };
    }

    r.cast::<c_void>()
}

/// Idiomatic allocation wrapper for Rust kernel code.
///
/// # Safety
///
/// The caller must eventually free the page with [`free_page`].
pub unsafe fn alloc_page() -> Option<NonNull<u8>> {
    NonNull::new(unsafe { kalloc() }.cast::<u8>())
}

/// Idiomatic free wrapper for Rust kernel code.
///
/// # Safety
///
/// `page` must point to a page returned by [`alloc_page`] or [`kalloc`] and
/// must not already have been freed.
pub unsafe fn free_page(page: NonNull<u8>) {
    unsafe { kfree(page.as_ptr().cast::<c_void>()) };
}
