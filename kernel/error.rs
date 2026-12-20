//! Kernel error codes.

pub(crate) use crate::abi::Errno;

/// Result type used by internal kernel and syscall code.
pub(crate) type KResult<T> = Result<T, Errno>;
