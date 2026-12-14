//! Kernel memory and string routines.
//!
//! This module provides two layers:
//!
//! - idiomatic Rust helpers operating on byte slices and pointers;
//! - C-compatible exported functions retained while the rest of the kernel is
//!   still written in C.
//!
//! The low-level byte loops use volatile accesses so LLVM does not turn them
//! back into calls to `memcpy`, `memmove`, or `memset`, which would recurse
//! into these same implementations.

use core::cmp::Ordering;
use core::ffi::c_void;
use core::ptr::{read_volatile, write_volatile};

// ---------------------------------------------------------------------------
// Idiomatic Rust API
// ---------------------------------------------------------------------------

/// Fill a byte slice with `value`.
pub fn fill(dst: &mut [u8], value: u8) {
    unsafe { fill_raw(dst.as_mut_ptr(), value, dst.len()) };
}

/// Lexicographically compare two byte slices.
///
/// This compares all bytes, including embedded NUL bytes.
pub fn compare(a: &[u8], b: &[u8]) -> Ordering {
    let n = a.len().min(b.len());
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
    unsafe { copy_raw(dst.as_mut_ptr(), src.as_ptr(), n) };
    if n < dst.len() {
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
    unsafe { copy_raw(dst.as_mut_ptr(), src.as_ptr(), n) };
    dst[n] = 0;
    n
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

// ---------------------------------------------------------------------------
// Raw helpers for pointer-based kernel code
// ---------------------------------------------------------------------------

/// Fill `len` bytes at `dst` with `value`.
///
/// # Safety
///
/// `dst` must be valid for writes of `len` bytes.
pub(crate) unsafe fn fill_raw(dst: *mut u8, value: u8, len: usize) {
    let mut i = 0usize;
    while i < len {
        unsafe { write_volatile(dst.add(i), value) };
        i += 1;
    }
}

/// Compare `len` bytes at `a` and `b`, returning their byte difference.
///
/// # Safety
///
/// Both pointers must be valid for reads of `len` bytes.
pub(crate) unsafe fn compare_raw(a: *const u8, b: *const u8, len: usize) -> i32 {
    let mut i = 0usize;
    while i < len {
        let x = unsafe { read_volatile(a.add(i)) };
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
pub(crate) unsafe fn copy_raw(dst: *mut u8, src: *const u8, len: usize) {
    if len == 0 {
        return;
    }

    let s = src as usize;
    let d = dst as usize;
    if s < d && s.saturating_add(len) > d {
        let mut i = len;
        while i > 0 {
            i -= 1;
            let b = unsafe { read_volatile(src.add(i)) };
            unsafe { write_volatile(dst.add(i), b) };
        }
    } else {
        let mut i = 0usize;
        while i < len {
            let b = unsafe { read_volatile(src.add(i)) };
            unsafe { write_volatile(dst.add(i), b) };
            i += 1;
        }
    }
}

/// Return the length of the C-style string at `s`.
///
/// # Safety
///
/// `s` must point to a NUL-terminated string.
pub(crate) unsafe fn c_str_len_raw(s: *const u8) -> usize {
    let mut n = 0usize;
    while unsafe { read_volatile(s.add(n)) } != 0 {
        n += 1;
    }
    n
}

/// Compare up to `max` bytes of two C-style strings.
///
/// # Safety
///
/// Both pointers must be valid for up to `max` bytes or until a NUL byte.
pub(crate) unsafe fn compare_cstr_raw(a: *const u8, b: *const u8, max: usize) -> i32 {
    let mut i = 0usize;
    while i < max {
        let x = unsafe { read_volatile(a.add(i)) };
        let y = unsafe { read_volatile(b.add(i)) };
        if x == 0 || x != y {
            return x as i32 - y as i32;
        }
        i += 1;
    }
    0
}

/// Copy up to `len` bytes with `strncpy` semantics, zero-filling the rest.
///
/// # Safety
///
/// `dst` must be valid for writes of `len` bytes. `src` must be valid for reads
/// up to `len` bytes or until a NUL byte.
pub(crate) unsafe fn copy_fixed_raw(dst: *mut u8, src: *const u8, len: usize) {
    let mut i = 0usize;
    while i < len {
        let c = unsafe { read_volatile(src.add(i)) };
        unsafe { write_volatile(dst.add(i), c) };
        i += 1;
        if c == 0 {
            break;
        }
    }
    while i < len {
        unsafe { write_volatile(dst.add(i), 0) };
        i += 1;
    }
}

/// Copy a C-style string with `safestrcpy` semantics.
///
/// # Safety
///
/// `dst` must be valid for writes of `cap` bytes. `src` must be valid for reads
/// up to `cap - 1` bytes or until a NUL byte.
pub(crate) unsafe fn copy_cstr_raw(dst: *mut u8, src: *const u8, cap: usize) {
    if cap == 0 {
        return;
    }

    let mut i = 0usize;
    while i + 1 < cap {
        let c = unsafe { read_volatile(src.add(i)) };
        unsafe { write_volatile(dst.add(i), c) };
        i += 1;
        if c == 0 {
            break;
        }
    }
    unsafe { write_volatile(dst.add(i), 0) };
}

// ---------------------------------------------------------------------------
// C-compatible exports
// ---------------------------------------------------------------------------

#[no_mangle]
#[inline(never)]
pub(crate) unsafe extern "C" fn memset(dst: *mut c_void, c: i32, n: usize) -> *mut c_void {
    unsafe { fill_raw(dst.cast::<u8>(), c as u8, n) };
    dst
}

#[no_mangle]
#[inline(never)]
pub(crate) unsafe extern "C" fn memcmp(v1: *const c_void, v2: *const c_void, n: usize) -> i32 {
    unsafe { compare_raw(v1.cast::<u8>(), v2.cast::<u8>(), n) }
}

#[no_mangle]
#[inline(never)]
pub(crate) unsafe extern "C" fn bcmp(v1: *const c_void, v2: *const c_void, n: usize) -> i32 {
    unsafe { compare_raw(v1.cast::<u8>(), v2.cast::<u8>(), n) }
}

#[no_mangle]
#[inline(never)]
pub(crate) unsafe extern "C" fn memmove(
    dst: *mut c_void,
    src: *const c_void,
    n: usize,
) -> *mut c_void {
    unsafe { copy_raw(dst.cast::<u8>(), src.cast::<u8>(), n) };
    dst
}

// memcpy exists to placate GCC. Use memmove semantics.
#[no_mangle]
#[inline(never)]
pub(crate) unsafe extern "C" fn memcpy(
    dst: *mut c_void,
    src: *const c_void,
    n: usize,
) -> *mut c_void {
    unsafe { copy_raw(dst.cast::<u8>(), src.cast::<u8>(), n) };
    dst
}

#[no_mangle]
#[inline(never)]
pub(crate) unsafe extern "C" fn strncmp(p: *const u8, q: *const u8, n: usize) -> i32 {
    unsafe { compare_cstr_raw(p, q, n) }
}

#[no_mangle]
#[inline(never)]
pub(crate) unsafe extern "C" fn strncpy(s: *mut u8, t: *const u8, n: i32) -> *mut u8 {
    if n > 0 {
        unsafe { copy_fixed_raw(s, t, n as usize) };
    }
    s
}

/// Like `strncpy` but guaranteed to NUL-terminate.
#[no_mangle]
#[inline(never)]
pub(crate) unsafe extern "C" fn safestrcpy(s: *mut u8, t: *const u8, n: i32) -> *mut u8 {
    if n > 0 {
        unsafe { copy_cstr_raw(s, t, n as usize) };
    }
    s
}

#[no_mangle]
#[inline(never)]
pub(crate) unsafe extern "C" fn strlen(s: *const u8) -> usize {
    unsafe { c_str_len_raw(s) }
}
