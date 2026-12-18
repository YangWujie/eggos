#ifndef XV6_PAGE_CONSTS_H
#define XV6_PAGE_CONSTS_H

// Single source of truth for page geometry. Assembly includes this header
// directly, and kernel/build.rs generates the matching Rust constants.
#define PGSIZE 4096
#define PGSHIFT 12

#endif
