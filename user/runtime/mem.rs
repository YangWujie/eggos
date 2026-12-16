//! Allocator: a port of xv6's Kernighan & Ritchie `umalloc.c`, exposed as
//! Rust's `GlobalAlloc` for `Vec`/`String`.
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

/// A non-null pointer to an allocator block header.
///
/// The pointer is either the static sentinel in `State::base`, a free-list
/// entry, or the header immediately before an allocated payload.
#[derive(Clone, Copy, PartialEq, Eq)]
struct BlockPtr(NonNull<Header>);

impl BlockPtr {
    #[inline]
    fn header(self) -> *mut Header {
        self.0.as_ptr()
    }

    #[inline]
    fn addr(self) -> usize {
        self.0.as_ptr() as usize
    }

    #[inline]
    fn size(self) -> usize {
        unsafe { (*self.header()).size }
    }

    #[inline]
    fn set_size(self, units: usize) {
        unsafe { (*self.header()).size = units }
    }

    #[inline]
    fn next(self) -> Option<Self> {
        unsafe { NonNull::new((*self.header()).next).map(Self) }
    }

    #[inline]
    fn set_next(self, next: Option<Self>) {
        let next = next.map_or(ptr::null_mut(), Self::header);
        unsafe { (*self.header()).next = next };
    }

    #[inline]
    fn payload(self) -> NonNull<u8> {
        // SAFETY: every `BlockPtr` refers to a full `Header` allocation.
        unsafe { NonNull::new_unchecked(self.header().add(1).cast::<u8>()) }
    }

    /// Recover the header immediately before an allocated payload.
    ///
    /// # Safety
    ///
    /// `payload` must point just past a valid allocator `Header`.
    #[inline]
    unsafe fn from_payload(payload: NonNull<u8>) -> Self {
        let header = unsafe { payload.as_ptr().cast::<Header>().sub(1) };
        Self(NonNull::new(header).expect("allocator header"))
    }

    /// Advance by `units` header-sized units within the same heap block.
    ///
    /// # Safety
    ///
    /// The resulting address must remain within the block containing `self`.
    #[inline]
    unsafe fn add_units(self, units: usize) -> Self {
        Self(unsafe { NonNull::new_unchecked(self.header().add(units)) })
    }
}

struct State {
    base: Header,
    /// `None` until `init` runs.
    freep: Option<BlockPtr>,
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
        freep: None,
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
        let base = BlockPtr(
            NonNull::new(unsafe { ptr::addr_of_mut!((*st).base) })
                .expect("allocator base sentinel"),
        );
        base.set_next(Some(base));
        base.set_size(0);
        unsafe { (*st).freep = Some(base) };
    }

    /// Grow the heap and add the new block to the free list.
    ///
    /// Returns the new free-list cursor, as the K&R allocator does.
    ///
    /// # Safety
    ///
    /// The caller must have exclusive access to the allocator state.
    unsafe fn morecore(&self, nu: usize) -> Option<BlockPtr> {
        let nu = nu.max(MIN_UNITS);
        let bytes = nu.checked_mul(HEADER_SIZE)?;
        if bytes > i32::MAX as usize {
            return None;
        }

        let p = sys::sbrk(bytes as i32);
        if p as isize == -1 {
            return None;
        }

        let hp = BlockPtr(NonNull::new(p.cast::<Header>())?);
        hp.set_size(nu);
        hp.set_next(None);

        // Insert the payload of the new block, just like free((hp + 1)).
        let payload = hp.payload();
        unsafe { self.free_impl(payload) };

        unsafe { (*self.state()).freep }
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
        if unsafe { (*st).freep }.is_none() {
            unsafe { self.init() };
        }

        let mut prevp = unsafe { (*st).freep.expect("allocator initialized") };
        let mut p = prevp.next().expect("free list next");
        loop {
            let psize = p.size();

            if psize >= nunits {
                if psize == nunits {
                    prevp.set_next(p.next());
                } else {
                    p.set_size(psize - nunits);
                    p = unsafe { p.add_units(psize - nunits) };
                    p.set_size(nunits);
                }
                unsafe { (*st).freep = Some(prevp) };
                return Some(p.payload());
            }

            if Some(p) == unsafe { (*st).freep } {
                p = unsafe { self.morecore(nunits)? };
            }

            prevp = p;
            p = p.next().expect("free list next");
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
        if unsafe { (*st).freep }.is_none() {
            unsafe { self.init() };
        }

        let bp = unsafe { BlockPtr::from_payload(ap) };
        let freep = unsafe { (*st).freep.expect("allocator initialized") };

        // Find the free-list predecessor of bp.
        let mut p = freep;
        loop {
            let pnext = p.next().expect("free list next");
            let (bp_addr, p_addr, pnext_addr) = (bp.addr(), p.addr(), pnext.addr());
            if (bp_addr > p_addr && bp_addr < pnext_addr)
                || (p_addr >= pnext_addr && (bp_addr > p_addr || bp_addr < pnext_addr))
            {
                break;
            }
            p = pnext;
            if p == freep {
                break;
            }
        }

        let pnext = p.next().expect("free list next");
        let bsize = bp.size();
        if unsafe { bp.add_units(bsize) } == pnext {
            bp.set_size(bsize + pnext.size());
            bp.set_next(pnext.next());
        } else {
            bp.set_next(Some(pnext));
        }

        let psize = p.size();
        let bsize = bp.size();
        if unsafe { p.add_units(psize) } == bp {
            p.set_size(psize + bsize);
            p.set_next(bp.next());
        } else {
            p.set_next(Some(bp));
        }

        unsafe { (*st).freep = Some(p) };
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

/// Raw allocation hooks used only by memory-exhaustion tests.
pub mod testing {
    use super::GLOBAL;
    use core::ptr::NonNull;

    /// Allocate `n` bytes directly from the user allocator.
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
}
