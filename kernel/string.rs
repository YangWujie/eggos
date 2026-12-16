//! Kernel memory and string routines.
//!
//! Provides idiomatic Rust slice helpers and the compiler-builtin memory
//! intrinsics (`memset`, `memcmp`, `bcmp`, `memmove`, `memcpy`) required in
//! `#![no_std]`.
//!
//! Private raw byte loops use volatile accesses so LLVM does not turn them
//! back into calls to `memcpy`, `memmove`, or `memset`, which would recurse
//! into these same implementations. The slice-level callers validate lengths
//! and pointer validity before invoking those raw helpers.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::cmp::Ordering;
use core::ffi::c_void;
use core::ptr::{read_volatile, write_volatile};

// ---------------------------------------------------------------------------
// Idiomatic Rust API
// ---------------------------------------------------------------------------

/// Fill a byte slice with `value`.
pub fn fill(dst: &mut [u8], value: u8) {
    // SAFETY: `dst.as_mut_ptr()` is valid for `dst.len()` writable bytes.
    unsafe { fill_raw(dst.as_mut_ptr(), value, dst.len()) };
}

/// Lexicographically compare two byte slices.
///
/// This compares all bytes, including embedded NUL bytes.
pub fn compare(a: &[u8], b: &[u8]) -> Ordering {
    let n = a.len().min(b.len());
    // SAFETY: both slices are valid for `n` readable bytes.
    let diff = unsafe { compare_raw(a.as_ptr(), b.as_ptr(), n) };
    if diff < 0 {
        Ordering::Less
    } else if diff > 0 {
        Ordering::Greater
    } else {
        a.len().cmp(&b.len())
    }
}

/// Compare up to `max` bytes of two C-style strings.
///
/// Stops at the first NUL byte in either input, matching `strncmp`.
pub fn compare_cstr(a: &[u8], b: &[u8], max: usize) -> Ordering {
    let an = c_str_len(a).min(max);
    let bn = c_str_len(b).min(max);
    compare(&a[..an], &b[..bn])
}

/// Copy `min(dst.len(), src.len())` bytes and return the number copied.
///
/// This does not stop at NUL bytes.
pub fn copy(dst: &mut [u8], src: &[u8]) -> usize {
    let n = dst.len().min(src.len());
    // SAFETY: `n <= src.len()` and `n <= dst.len()`, so both ranges are valid.
    unsafe { copy_raw(dst.as_mut_ptr(), src.as_ptr(), n) };
    n
}

/// `strncpy`-style copy into a fixed-size buffer.
///
/// Copies up to `dst.len()` bytes from the C-style string in `src`, stopping at
/// the first NUL, and zero-fills the remainder. Returns the number of source
/// bytes copied, excluding padding.
pub fn copy_fixed(dst: &mut [u8], src: &[u8]) -> usize {
    let n = dst.len().min(c_str_len(src));
    // SAFETY: `n` is bounded by both source and destination slice lengths.
    unsafe { copy_raw(dst.as_mut_ptr(), src.as_ptr(), n) };
    if n < dst.len() {
        // SAFETY: `dst.as_mut_ptr().add(n)` addresses the remaining
        // `dst.len() - n` writable bytes of `dst`.
        unsafe { fill_raw(dst.as_mut_ptr().add(n), 0, dst.len() - n) };
    }
    n
}

/// `safestrcpy`-style copy.
///
/// Copies at most `dst.len() - 1` bytes from the C-style string in `src`,
/// stops at the first NUL, and always NUL-terminates a nonempty destination.
/// Returns the number of bytes copied, excluding the terminator.
pub fn copy_cstr(dst: &mut [u8], src: &[u8]) -> usize {
    if dst.is_empty() {
        return 0;
    }
    let n = c_str_len(src).min(dst.len() - 1);
    // SAFETY: `n` is bounded by `src.len()` and `dst.len() - 1`.
    unsafe { copy_raw(dst.as_mut_ptr(), src.as_ptr(), n) };
    dst[n] = 0;
    n
}

/// Borrow a value's object representation as bytes.
///
/// # Safety
///
/// `T` must be plain-old-data with no uninitialized padding bytes, and all of
/// its byte patterns must be initialized.
pub(crate) unsafe fn bytes_of<T>(value: &T) -> &[u8] {
    // SAFETY: caller guarantees the value has no uninitialized padding and is
    // fully initialized; the slice covers exactly the live value.
    unsafe {
        core::slice::from_raw_parts((value as *const T).cast::<u8>(), core::mem::size_of::<T>())
    }
}

/// Mutably borrow a value's object representation as bytes.
///
/// # Safety
///
/// `T` must be plain-old-data with no invalid bit patterns; callers must not
/// write bytes that do not form a valid `T`.
pub(crate) unsafe fn bytes_mut_of<T>(value: &mut T) -> &mut [u8] {
    // SAFETY: `value` is exclusively borrowed, the slice covers exactly it, and
    // the caller guarantees writes will keep `T` valid.
    unsafe {
        core::slice::from_raw_parts_mut((value as *mut T).cast::<u8>(), core::mem::size_of::<T>())
    }
}

/// Return the length of a C-style string, excluding the NUL terminator.
///
/// If no NUL byte is present, returns the full slice length.
pub fn c_str_len(buf: &[u8]) -> usize {
    buf.iter().position(|&b| b == 0).unwrap_or(buf.len())
}

/// Interpret a NUL-terminated byte buffer as a UTF-8 string slice.
pub fn cstr_as_str(buf: &[u8]) -> &str {
    core::str::from_utf8(&buf[..c_str_len(buf)]).unwrap_or("?")
}

/// Fill `len` bytes at `dst` with `value`.
///
/// # Safety
///
/// `dst` must be valid for writes of `len` bytes.
unsafe fn fill_raw(dst: *mut u8, value: u8, len: usize) {
    let mut i = 0usize;
    while i < len {
        // SAFETY: caller guarantees `dst` is writable for `len` bytes and
        // `i < len`; volatile access prevents intrinsic recursion.
        unsafe { write_volatile(dst.add(i), value) };
        i += 1;
    }
}

/// Compare `len` bytes at `a` and `b`, returning their byte difference.
///
/// # Safety
///
/// Both pointers must be valid for reads of `len` bytes.
unsafe fn compare_raw(a: *const u8, b: *const u8, len: usize) -> i32 {
    let mut i = 0usize;
    while i < len {
        // SAFETY: caller guarantees both pointers are readable for `len`
        // bytes and `i < len`; volatile loads prevent intrinsic recursion.
        let x = unsafe { read_volatile(a.add(i)) };
        // SAFETY: same bounds as above for the second pointer.
        let y = unsafe { read_volatile(b.add(i)) };
        if x != y {
            return x as i32 - y as i32;
        }
        i += 1;
    }
    0
}

/// Copy `len` bytes with `memmove` semantics.
///
/// # Safety
///
/// `dst` must be valid for writes and `src` for reads of `len` bytes. The
/// ranges may overlap.
unsafe fn copy_raw(dst: *mut u8, src: *const u8, len: usize) {
    if len == 0 {
        return;
    }

    let s = src as usize;
    let d = dst as usize;
    if s < d && s.saturating_add(len) > d {
        let mut i = len;
        while i > 0 {
            i -= 1;
            // SAFETY: caller guarantees `src`/`dst` are valid for `len` bytes;
            // backwards traversal preserves memmove semantics on overlap.
            let b = unsafe { read_volatile(src.add(i)) };
            // SAFETY: same range validity for the destination write.
            unsafe { write_volatile(dst.add(i), b) };
        }
    } else {
        let mut i = 0usize;
        while i < len {
            // SAFETY: caller guarantees `src`/`dst` are valid for `len` bytes;
            // forward traversal is safe when ranges do not overlap this way.
            let b = unsafe { read_volatile(src.add(i)) };
            // SAFETY: same range validity for the destination write.
            unsafe { write_volatile(dst.add(i), b) };
            i += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// C-compatible exports
// ---------------------------------------------------------------------------

#[no_mangle]
#[inline(never)]
pub(crate) unsafe extern "C" fn memset(dst: *mut c_void, c: i32, n: usize) -> *mut c_void {
    // SAFETY: compiler-intrinsic caller guarantees `dst` is valid for `n` bytes.
    unsafe { fill_raw(dst.cast::<u8>(), c as u8, n) };
    dst
}

#[no_mangle]
#[inline(never)]
pub(crate) unsafe extern "C" fn memcmp(v1: *const c_void, v2: *const c_void, n: usize) -> i32 {
    // SAFETY: compiler-intrinsic caller guarantees both inputs cover `n` bytes.
    unsafe { compare_raw(v1.cast::<u8>(), v2.cast::<u8>(), n) }
}

#[no_mangle]
#[inline(never)]
pub(crate) unsafe extern "C" fn bcmp(v1: *const c_void, v2: *const c_void, n: usize) -> i32 {
    // SAFETY: compiler-intrinsic caller guarantees both inputs cover `n` bytes.
    unsafe { compare_raw(v1.cast::<u8>(), v2.cast::<u8>(), n) }
}

#[no_mangle]
#[inline(never)]
pub(crate) unsafe extern "C" fn memmove(
    dst: *mut c_void,
    src: *const c_void,
    n: usize,
) -> *mut c_void {
    // SAFETY: compiler-intrinsic caller guarantees non-null buffers valid for
    // `n` bytes; `copy_raw` handles overlap.
    unsafe { copy_raw(dst.cast::<u8>(), src.cast::<u8>(), n) };
    dst
}

// memcpy exists to satisfy LLVM/compiler builtins. Use memmove semantics.
#[no_mangle]
#[inline(never)]
pub(crate) unsafe extern "C" fn memcpy(
    dst: *mut c_void,
    src: *const c_void,
    n: usize,
) -> *mut c_void {
    // SAFETY: compiler-intrinsic caller guarantees non-null buffers valid for
    // `n` bytes; `copy_raw` also handles accidental overlap safely.
    unsafe { copy_raw(dst.cast::<u8>(), src.cast::<u8>(), n) };
    dst
}
