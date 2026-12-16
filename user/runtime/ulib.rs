//! Small Rust helpers shared by user programs.

use crate::sys;
use crate::{String, Vec};

/// xv6's atoi: leading decimal digits only, no sign.
pub fn atoi_str(s: &str) -> i32 {
    let mut n: i32 = 0;
    for &c in s.as_bytes() {
        if c.is_ascii_digit() {
            n = n.wrapping_mul(10).wrapping_add((c - b'0') as i32);
        } else {
            break;
        }
    }
    n
}

/// Convert the kernel-provided `(argc, argv)` into owned Rust strings.
///
/// # Safety
///
/// `argv` must point to an array of at least `argc` pointers, each pointing
/// to a NUL-terminated byte string or being null.
pub unsafe fn args(argc: usize, argv: *const *const u8) -> Vec<String> {
    let mut v = Vec::with_capacity(argc);
    for i in 0..argc {
        // SAFETY: args requires argv to contain at least argc valid pointers; reading argv[i] stays within that array.
        let p = unsafe { *argv.add(i) };
        if p.is_null() {
            break;
        }
        // SAFETY: args requires each non-null argv pointer to reference a NUL-terminated byte string valid for the call.
        v.push(unsafe { sys::cstr_to_string(p) });
    }
    v
}
