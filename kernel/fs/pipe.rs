//! Pipe implementation.

use core::ptr::{self, NonNull};

use crate::error::{Errno, KResult};
use crate::fs::file::{reserve_file_slot, FileKind, FileRef};
use crate::mm::kalloc::PhysPage;
use crate::mm::UserAddr;
use crate::param::PIPESIZE;
use crate::proc::process::CurrentProc;
use crate::proc::sched::{sleep_interruptible, wakeup};
use crate::sync::spinlock::SpinLock;
use crate::sync::wait::WaitChannel;

struct PipeState {
    data: [u8; PIPESIZE],
    nread: u32,
    nwrite: u32,
    readopen: bool,
    writeopen: bool,
}

struct Pipe {
    state: SpinLock<PipeState>,
    read_chan: u8,
    write_chan: u8,
}

impl Pipe {
    const fn new() -> Self {
        Self {
            state: SpinLock::new_with(
                "pipe",
                PipeState {
                    data: [0; PIPESIZE],
                    nread: 0,
                    nwrite: 0,
                    readopen: true,
                    writeopen: true,
                },
            ),
            read_chan: 0,
            write_chan: 0,
        }
    }

    #[inline]
    fn read_channel(&self) -> WaitChannel {
        WaitChannel::from_ref(&self.read_chan)
    }

    #[inline]
    fn write_channel(&self) -> WaitChannel {
        WaitChannel::from_ref(&self.write_chan)
    }

    fn read(&self, current: &mut CurrentProc, addr: UserAddr, n: usize) -> KResult<usize> {
        let mut guard = self.state.lock();

        loop {
            if n == 0 || guard.nread != guard.nwrite || !guard.writeopen {
                break;
            }

            let Some(next) = sleep_interruptible(self.read_channel(), guard) else {
                return Err(Errno::Fault);
            };
            guard = next;
        }

        let mut i = 0usize;
        while i < n {
            if guard.nread == guard.nwrite {
                break;
            }

            let ch = guard.data[(guard.nread as usize) % PIPESIZE];

            let Some(dst) = addr.checked_add(i as u64) else {
                if i == 0 {
                    return Err(Errno::Fault);
                }
                break;
            };
            if current.copyout(dst, &[ch]).is_err() {
                if i == 0 {
                    return Err(Errno::Fault);
                }
                break;
            }

            guard.nread = guard.nread.wrapping_add(1);
            i += 1;
        }

        wakeup(self.write_channel());
        drop(guard);
        Ok(i)
    }

    fn write(&self, current: &mut CurrentProc, addr: UserAddr, n: usize) -> KResult<usize> {
        let mut guard = self.state.lock();
        let mut i = 0usize;

        while i < n {
            if !guard.readopen || current.killed() {
                drop(guard);
                return Err(Errno::Fault);
            }

            if guard.nwrite == guard.nread.wrapping_add(PIPESIZE as u32) {
                wakeup(self.read_channel());
                let Some(next) = sleep_interruptible(self.write_channel(), guard) else {
                    return Err(Errno::Fault);
                };
                guard = next;
            } else {
                let mut buf = [0u8; 1];
                let Some(src) = addr.checked_add(i as u64) else {
                    if i == 0 {
                        return Err(Errno::Fault);
                    }
                    break;
                };
                if current.copyin(src, &mut buf).is_err() {
                    if i == 0 {
                        return Err(Errno::Fault);
                    }
                    break;
                }
                let ch = buf[0];

                let index = (guard.nwrite as usize) % PIPESIZE;
                guard.data[index] = ch;
                guard.nwrite = guard.nwrite.wrapping_add(1);
                i += 1;
            }
        }

        wakeup(self.read_channel());
        drop(guard);
        Ok(i)
    }

    /// Mark one end closed; return true when both ends are closed.
    fn close(&self, writable: bool) -> bool {
        let mut guard = self.state.lock();

        if writable {
            guard.writeopen = false;
            wakeup(self.read_channel());
        } else {
            guard.readopen = false;
            wakeup(self.write_channel());
        }

        !guard.readopen && !guard.writeopen
    }
}

/// Owned handle to one end of a pipe.
pub(crate) struct PipeEnd {
    pi: NonNull<Pipe>,
    writable: bool,
}

impl PipeEnd {
    fn new(pi: *mut Pipe, writable: bool) -> Self {
        Self {
            pi: NonNull::new(pi).expect("pipe endpoint"),
            writable,
        }
    }

    fn pipe(&self) -> &Pipe {
        // SAFETY: `PipeEnd` owns a live, initialized `NonNull<Pipe>` until
        // drop; the pipe page is freed only by the final endpoint's drop,
        // after this reference is no longer used.
        unsafe { &*self.pi.as_ptr() }
    }

    pub(crate) fn read(
        &self,
        current: &mut CurrentProc,
        addr: UserAddr,
        n: usize,
    ) -> KResult<usize> {
        self.pipe().read(current, addr, n)
    }

    pub(crate) fn write(
        &self,
        current: &mut CurrentProc,
        addr: UserAddr,
        n: usize,
    ) -> KResult<usize> {
        self.pipe().write(current, addr, n)
    }
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        let pi = self.pi.as_ptr();
        let free = self.pipe().close(self.writable);

        if free {
            // SAFETY: both endpoints are gone and the pipe lock was dropped
            // by `close`, so this final endpoint exclusively owns the pipe
            // page and can reclaim it.
            unsafe { drop(PhysPage::from_phys(pi as u64)) };
        }
    }
}

pub(crate) fn pipealloc() -> KResult<(FileRef, FileRef)> {
    let Some(read_slot) = reserve_file_slot() else {
        return Err(Errno::NoMem);
    };
    let Some(write_slot) = reserve_file_slot() else {
        return Err(Errno::NoMem);
    };

    let Some(page) = PhysPage::alloc() else {
        return Err(Errno::NoMem);
    };
    let pi = page.into_ptr().cast::<Pipe>();

    // SAFETY: `page` is a freshly allocated page transferred to the pipe
    // lifetime; `ptr::write` initializes the whole `Pipe` value before
    // endpoints can access it (the allocator's junk bytes remain outside it).
    unsafe { ptr::write(pi, Pipe::new()) };

    let read_file = read_slot.commit(FileKind::Pipe(PipeEnd::new(pi, false)), true, false);
    let write_file = write_slot.commit(FileKind::Pipe(PipeEnd::new(pi, true)), false, true);

    Ok((read_file, write_file))
}
