//! Allocator: a port of xv6's Kernighan & Ritchie `umalloc.c`, exposed as
//! Rust's `GlobalAlloc` for `Vec`/`String`, plus raw helpers used by the
//! memory-exhaustion test.
//!
//! # Invariants
//!
//! - The free list is circular, with `State::base` as its sentinel.
//! - Every block is a whole number of `Header`-sized units.
//! - Free blocks never overlap and are kept in address order.
//! - A pointer passed to `free_impl` came from `malloc_impl` and has not
//!   already been freed.
//! - `sbrk` returns page-aligned memory or `(char *)-1`.
//! - xv6 user processes are single-threaded, so allocator calls never overlap.

#![deny(unsafe_op_in_unsafe_fn)]

use crate::sys;
use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr::{self, NonNull};

#[repr(C)]
struct Header {
    next: *mut Header,
    /// Block size in `Header` units (not bytes).
    size: usize,
}

const HEADER_SIZE: usize = core::mem::size_of::<Header>();
const MIN_UNITS: usize = 4096;

// The allocator's alignment contract is one header unit.
const _: () = assert!(HEADER_SIZE == 2 * core::mem::size_of::<usize>());
const _: () = assert!(core::mem::align_of::<Header>() <= HEADER_SIZE);

struct State {
    base: Header,
    /// Null until `init` runs.
    freep: *mut Header,
}

pub struct UserAlloc {
    state: UnsafeCell<State>,
}

// SAFETY: xv6 user processes are single-threaded, so `GlobalAlloc` is never
// entered concurrently. If threads are ever added, this needs a lock.
unsafe impl Sync for UserAlloc {}

#[global_allocator]
static GLOBAL: UserAlloc = UserAlloc {
    state: UnsafeCell::new(State {
        base: Header {
            next: ptr::null_mut(),
            size: 0,
        },
        freep: ptr::null_mut(),
    }),
};

impl UserAlloc {
    #[inline]
    unsafe fn state(&self) -> *mut State {
        self.state.get()
    }

    /// Initialize the circular free list with `base` as its sentinel.
    ///
    /// # Safety
    ///
    /// The caller must have exclusive access to the allocator state.
    unsafe fn init(&self) {
        let st = unsafe { self.state() };
        let base = unsafe { ptr::addr_of_mut!((*st).base) };
        unsafe {
            (*base).next = base;
            (*base).size = 0;
            (*st).freep = base;
        }
    }

    /// Grow the heap and add the new block to the free list.
    ///
    /// Returns the free-list sentinel, as the K&R allocator does.
    ///
    /// # Safety
    ///
    /// The caller must have exclusive access to the allocator state.
    unsafe fn morecore(&self, nu: usize) -> Option<NonNull<Header>> {
        let nu = nu.max(MIN_UNITS);
        let bytes = nu.checked_mul(HEADER_SIZE)?;
        if bytes > i32::MAX as usize {
            return None;
        }

        let p = sys::sbrk(bytes as i32);
        if p as isize == -1 {
            return None;
        }

        let hp = p.cast::<Header>();
        unsafe {
            (*hp).size = nu;
            (*hp).next = ptr::null_mut();
        }

        // Insert the payload of the new block, just like free((hp + 1)).
        let payload = unsafe { NonNull::new_unchecked(hp.add(1).cast::<u8>()) };
        unsafe { self.free_impl(payload) };

        let freep = unsafe { (*self.state()).freep };
        NonNull::new(freep)
    }

    /// Allocate at least `nbytes` bytes. Returns `None` when out of memory.
    ///
    /// # Safety
    ///
    /// The caller must have exclusive access to the allocator state.
    unsafe fn malloc_impl(&self, nbytes: usize) -> Option<NonNull<u8>> {
        let nunits = nbytes
            .checked_add(HEADER_SIZE - 1)?
            .checked_div(HEADER_SIZE)?
            .checked_add(1)?;

        let st = unsafe { self.state() };
        if unsafe { (*st).freep }.is_null() {
            unsafe { self.init() };
        }

        let mut prevp = unsafe { (*st).freep };
        let mut p = unsafe { (*prevp).next };
        loop {
            let psize = unsafe { (*p).size };

            if psize >= nunits {
                if psize == nunits {
                    unsafe { (*prevp).next = (*p).next };
                } else {
                    unsafe {
                        (*p).size = psize - nunits;
                        p = p.add((*p).size);
                        (*p).size = nunits;
                    }
                }
                unsafe { (*st).freep = prevp };
                return NonNull::new(unsafe { p.add(1).cast::<u8>() });
            }

            if p == unsafe { (*st).freep } {
                match unsafe { self.morecore(nunits) } {
                    Some(freep) => p = freep.as_ptr(),
                    None => return None,
                }
            }

            prevp = p;
            p = unsafe { (*p).next };
        }
    }

    /// Return a block to the free list, coalescing with neighbours.
    ///
    /// # Safety
    ///
    /// `ap` must come from `malloc_impl` and must not already be freed. The
    /// caller must have exclusive access to the allocator state.
    unsafe fn free_impl(&self, ap: NonNull<u8>) {
        let st = unsafe { self.state() };
        if unsafe { (*st).freep }.is_null() {
            unsafe { self.init() };
        }

        let bp = unsafe { ap.as_ptr().cast::<Header>().sub(1) };

        // Find the free-list predecessor of bp.
        let mut p = unsafe { (*st).freep };
        loop {
            let pnext = unsafe { (*p).next };
            if (bp > p && bp < pnext) || (p >= pnext && (bp > p || bp < pnext)) {
                break;
            }
            p = pnext;
            if p == unsafe { (*st).freep } {
                break;
            }
        }

        let pnext = unsafe { (*p).next };
        let bsize = unsafe { (*bp).size };
        if unsafe { bp.add(bsize) } == pnext {
            unsafe {
                (*bp).size = bsize + (*pnext).size;
                (*bp).next = (*pnext).next;
            }
        } else {
            unsafe { (*bp).next = pnext };
        }

        let psize = unsafe { (*p).size };
        let bsize = unsafe { (*bp).size };
        if unsafe { p.add(psize) } == bp {
            unsafe {
                (*p).size = psize + bsize;
                (*p).next = (*bp).next;
            }
        } else {
            unsafe { (*p).next = bp };
        }

        unsafe { (*st).freep = p };
    }
}

unsafe impl GlobalAlloc for UserAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // The K&R allocator hands out HEADER_SIZE-aligned blocks.
        if layout.align() > HEADER_SIZE {
            return ptr::null_mut();
        }
        match unsafe { self.malloc_impl(layout.size()) } {
            Some(p) => p.as_ptr(),
            None => ptr::null_mut(),
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        // SAFETY: GlobalAlloc guarantees that `ptr` is non-null here.
        let p = unsafe { NonNull::new_unchecked(ptr) };
        unsafe { self.free_impl(p) };
    }
}

/// Raw allocation used by `usertests::mem` to exhaust memory.
///
/// # Safety
///
/// The returned pointer must be freed with [`free_raw`].
#[doc(hidden)]
pub unsafe fn malloc_raw(n: usize) -> Option<NonNull<u8>> {
    unsafe { GLOBAL.malloc_impl(n) }
}

/// Free a pointer returned by [`malloc_raw`].
///
/// # Safety
///
/// `p` must come from [`malloc_raw`] and must not already be freed.
#[doc(hidden)]
pub unsafe fn free_raw(p: NonNull<u8>) {
    unsafe { GLOBAL.free_impl(p) };
}
