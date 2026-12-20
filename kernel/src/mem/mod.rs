//! Memory management: page tables, per-process address spaces, the heap and the
//! physical frame allocator.

pub mod address_space;
pub mod frame;
pub mod heap;
pub mod paging;
