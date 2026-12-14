//! Small Rust helpers shared by user programs.

use crate::sys;
use crate::{String, Vec};

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Stat {
    pub dev: i32,
    pub ino: u32,
    pub type_: i16,
    pub nlink: i16,
    pub size: u64,
}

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
        let p = unsafe { *argv.add(i) };
        if p.is_null() {
            break;
        }
        v.push(unsafe { sys::cstr_to_string(p) });
    }
    v
}
