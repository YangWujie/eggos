#include "page_consts.h"

        # qemu -kernel loads the kernel at 0x80000000
        # and causes each hart (i.e. CPU) to jump there.
        # kernel.ld causes the following code to
        # be placed at 0x80000000.
.section .text
.global _entry
_entry:
        # set up a stack for C.
        # stack0 reserves a PGSIZE-byte stack per possible CPU.
        # sp = stack0 + ((hartid + 1) * PGSIZE)
        la sp, stack0
        li a0, PGSIZE
        csrr a1, mhartid
        addi a1, a1, 1
        mul a0, a0, a1
        add sp, sp, a0
        # jump to start() in arch/start.rs
        call start
spin:
        j spin

        # Boot stacks for all possible harts.
.section .bss
.balign 16
.global stack0
stack0:
        .space PGSIZE * NCPU
