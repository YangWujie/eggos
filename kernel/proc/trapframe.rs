//! Process trapframe register layout and owning page.

use crate::mm::kalloc::PhysPage;

const TRAPFRAME_SIZE: usize = 288;

#[repr(C)]
// Layout matches trampoline.S; not every saved register is read in Rust.
#[allow(dead_code)]
pub(crate) struct Trapframe {
    pub(crate) kernel_satp: u64,
    pub(crate) kernel_sp: u64,
    pub(crate) kernel_trap: u64,
    pub(crate) epc: u64,
    pub(crate) kernel_hartid: u64,
    pub(crate) ra: u64,
    pub(crate) sp: u64,
    pub(crate) gp: u64,
    pub(crate) tp: u64,
    pub(crate) t0: u64,
    pub(crate) t1: u64,
    pub(crate) t2: u64,
    pub(crate) s0: u64,
    pub(crate) s1: u64,
    pub(crate) a0: u64,
    pub(crate) a1: u64,
    pub(crate) a2: u64,
    pub(crate) a3: u64,
    pub(crate) a4: u64,
    pub(crate) a5: u64,
    pub(crate) a6: u64,
    pub(crate) a7: u64,
    pub(crate) s2: u64,
    pub(crate) s3: u64,
    pub(crate) s4: u64,
    pub(crate) s5: u64,
    pub(crate) s6: u64,
    pub(crate) s7: u64,
    pub(crate) s8: u64,
    pub(crate) s9: u64,
    pub(crate) s10: u64,
    pub(crate) s11: u64,
    pub(crate) t3: u64,
    pub(crate) t4: u64,
    pub(crate) t5: u64,
    pub(crate) t6: u64,
}

/// Owned page holding a process's trapframe.
pub(crate) struct TrapframePage {
    page: PhysPage,
}

impl TrapframePage {
    pub(super) fn alloc() -> Option<Self> {
        Some(Self {
            page: PhysPage::alloc()?,
        })
    }

    #[inline]
    pub(super) fn as_page(&self) -> &PhysPage {
        &self.page
    }

    #[inline]
    pub(super) fn frame(&self) -> &Trapframe {
        // SAFETY: self.page is an owned, page-aligned Trapframe allocation and this borrow derives from &self.
        unsafe { &*self.page.as_ptr().cast::<Trapframe>() }
    }

    #[inline]
    pub(super) fn frame_mut(&mut self) -> &mut Trapframe {
        // SAFETY: &mut self exclusively owns the page and the Trapframe layout fits within it.
        unsafe { &mut *self.page.as_ptr().cast::<Trapframe>() }
    }

    pub(super) fn copy_from(&mut self, src: &TrapframePage) {
        let len = core::mem::size_of::<Trapframe>();
        self.page.bytes_mut()[..len].copy_from_slice(&src.page.bytes()[..len]);
    }
}

const _: () = assert!(core::mem::size_of::<Trapframe>() == TRAPFRAME_SIZE);
const _: () = assert!(core::mem::offset_of!(Trapframe, sp) == 48);
const _: () = assert!(core::mem::offset_of!(Trapframe, a0) == 112);
const _: () = assert!(core::mem::offset_of!(Trapframe, a1) == 120);
const _: () = assert!(core::mem::offset_of!(Trapframe, a7) == 168);
