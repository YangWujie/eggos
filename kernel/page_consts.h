#ifndef XV6_PAGE_CONSTS_H
#define XV6_PAGE_CONSTS_H

// Single source of truth for constants shared by boot assembly and generated
// Rust definitions.
#define PGSHIFT 12
#define PGSIZE (1L << PGSHIFT)
#define NCPU 8

#endif
