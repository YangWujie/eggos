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
//! - `sbrk` returns page-aligned memory or a negative error pointer.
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
        // SAFETY: self is a valid allocator block header pointer; the single-threaded allocator prevents concurrent mutation.
        unsafe { (*self.header()).size }
    }

    #[inline]
    fn set_size(self, units: usize) {
        // SAFETY: self is a valid allocator block header and the single-threaded allocator exclusively updates its metadata.
        unsafe { (*self.header()).size = units }
    }

    #[inline]
    fn next(self) -> Option<Self> {
        // SAFETY: self is a valid allocator block header; reading its next link is serialized by the single-threaded allocator.
        unsafe { NonNull::new((*self.header()).next).map(Self) }
    }

    #[inline]
    fn set_next(self, next: Option<Self>) {
        let next = next.map_or(ptr::null_mut(), Self::header);
        // SAFETY: self is a valid allocator block header and the single-threaded allocator exclusively links it.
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
        // SAFETY: from_payload requires payload to point just past a valid Header in the allocator heap.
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
        // SAFETY: add_units requires the resulting pointer to remain within the same block; NonNull is preserved by the caller contract.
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
        // SAFETY: init requires exclusive access to the allocator state and self.state points to the static State.
        let st = unsafe { self.state() };
        let base = BlockPtr(
            // SAFETY: st is the live allocator State and its base field address is valid for the block sentinel.
            NonNull::new(unsafe { ptr::addr_of_mut!((*st).base) })
                .expect("allocator base sentinel"),
        );
        base.set_next(Some(base));
        base.set_size(0);
        // SAFETY: init holds exclusive allocator access and st points to the live static State.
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
        if (p as isize) < 0 {
            return None;
        }

        let hp = BlockPtr(NonNull::new(p.cast::<Header>())?);
        hp.set_size(nu);
        hp.set_next(None);

        // Insert the payload of the new block, just like free((hp + 1)).
        let payload = hp.payload();
        // SAFETY: morecore holds exclusive allocator access and payload is the freshly sbrk-allocated block payload.
        unsafe { self.free_impl(payload) };

        // SAFETY: morecore holds exclusive allocator access and self.state points to the live State.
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

        // SAFETY: malloc_impl requires exclusive access to the allocator state and self.state is the live State.
        let st = unsafe { self.state() };
        // SAFETY: st is the live State and the single-threaded allocator exclusively accesses freep.
        if unsafe { (*st).freep }.is_none() {
            // SAFETY: malloc_impl holds exclusive allocator access and the free list is empty.
            unsafe { self.init() };
        }

        // SAFETY: st is live and both checks initialize freep before this load.
        let mut prevp = unsafe { (*st).freep.expect("allocator initialized") };
        let mut p = prevp.next().expect("free list next");
        loop {
            let psize = p.size();

            if psize >= nunits {
                if psize == nunits {
                    prevp.set_next(p.next());
                } else {
                    p.set_size(psize - nunits);
                    // SAFETY: the free block is split within the same block and excess units remain inside it.
                    p = unsafe { p.add_units(psize - nunits) };
                    p.set_size(nunits);
                }
                // SAFETY: st is live and malloc_impl holds exclusive allocator access.
                unsafe { (*st).freep = Some(prevp) };
                return Some(p.payload());
            }

            // SAFETY: st is live and this single-threaded allocator exclusively updates freep.
            if Some(p) == unsafe { (*st).freep } {
                // SAFETY: the free list has been initialized and malloc_impl holds exclusive allocator access.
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
        // SAFETY: free_impl requires exclusive allocator access and self.state is the live State.
        let st = unsafe { self.state() };
        // SAFETY: st is live and the single-threaded allocator exclusively accesses freep.
        if unsafe { (*st).freep }.is_none() {
            // SAFETY: free_impl holds exclusive allocator access and the free list is empty.
            unsafe { self.init() };
        }

        // SAFETY: free_impl requires ap to come from malloc_impl and not already be freed.
        let bp = unsafe { BlockPtr::from_payload(ap) };
        // SAFETY: st is live and both checks initialize freep before this load.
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
        // SAFETY: bp is a valid free-list block and bsize units were validated to lie within its allocation.
        if unsafe { bp.add_units(bsize) } == pnext {
            bp.set_size(bsize + pnext.size());
            bp.set_next(pnext.next());
        } else {
            bp.set_next(Some(pnext));
        }

        let psize = p.size();
        let bsize = bp.size();
        // SAFETY: p is a valid free-list block and psize units lie within its allocation.
        if unsafe { p.add_units(psize) } == bp {
            p.set_size(psize + bsize);
            p.set_next(bp.next());
        } else {
            p.set_next(Some(bp));
        }

        // SAFETY: st is live and free_impl holds exclusive allocator access.
        unsafe { (*st).freep = Some(p) };
    }
}

// SAFETY: xv6 user processes are single-threaded, so GlobalAlloc methods never race on allocator state.
unsafe impl GlobalAlloc for UserAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // The K&R allocator hands out HEADER_SIZE-aligned blocks.
        if layout.align() > HEADER_SIZE {
            return ptr::null_mut();
        }
        // SAFETY: GlobalAlloc::alloc is called with a valid Layout and no concurrent allocator access.
        match unsafe { self.malloc_impl(layout.size()) } {
            Some(p) => p.as_ptr(),
            None => ptr::null_mut(),
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        // SAFETY: GlobalAlloc guarantees that `ptr` is non-null here.
        let p = unsafe { NonNull::new_unchecked(ptr) };
        // SAFETY: GlobalAlloc::dealloc guarantees ptr is allocated and non-null; single-threaded access is exclusive.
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
        // SAFETY: malloc_raw requires the caller to hold exclusive access to the single-threaded allocator.
        unsafe { GLOBAL.malloc_impl(n) }
    }

    /// Free a pointer returned by [`malloc_raw`].
    ///
    /// # Safety
    ///
    /// `p` must come from [`malloc_raw`] and must not already be freed.
    #[doc(hidden)]
    pub unsafe fn free_raw(p: NonNull<u8>) {
        // SAFETY: free_raw requires p to come from malloc_raw and not already be freed; allocator access is exclusive.
        unsafe { GLOBAL.free_impl(p) };
    }
}
