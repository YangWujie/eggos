//! Kernel error codes.

/// Internal error type.
///
/// The xv6 syscall ABI reports every failure as -1; this enum exists so
/// internal code can distinguish causes and use `?`. The syscall dispatcher
/// maps every variant back to -1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Errno {
    Fault,
    BadFd,
    NoMem,
    Inval,
}

pub(crate) type KResult<T> = Result<T, Errno>;
