//! I-CC12: memory that is given back is overwritten first.
//!
//! A tenant's names and content pass through many buffers on their way
//! between the kernel and a server: a request, its encoding, a frame, an
//! answer, and what a growing `Vec` leaves behind. Overwriting each where it
//! is dropped would miss some. `kiseki-client` allocates through this
//! instead, so a wipe only has to drop what it holds.
//!
//! It does not cover memory that is still in use, the stack, and what C
//! libraries allocate.

use std::alloc::{GlobalAlloc, Layout};

/// `A`, with every block overwritten before it is freed.
pub struct Overwriting<A>(pub A);

// SAFETY: `A` does the allocating. `realloc` stays the trait's own, which
// allocates anew, copies, and frees the old block through `dealloc` below.
unsafe impl<A: GlobalAlloc> GlobalAlloc for Overwriting<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's promises are the same.
        unsafe { self.0.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's promises are the same.
        unsafe { self.0.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        // SAFETY: the block is `layout.size()` bytes long and the caller's
        // until it is freed. The empty assembly may read it, as far as the
        // compiler knows, so the write before it is not left out.
        unsafe {
            block.write_bytes(0, layout.size());
            std::arch::asm!("/* {0} */", in(reg) block, options(nostack, preserves_flags));
            self.0.dealloc(block, layout);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::System;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Counts the bytes that are not 0 in the blocks it gets back.
    #[derive(Default)]
    struct Inspecting {
        blocks: AtomicUsize,
        left: AtomicUsize,
    }

    // SAFETY: `System` does the allocating.
    unsafe impl GlobalAlloc for Inspecting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: the caller's promises are the same.
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
            // SAFETY: the block is initialised by the tests, and not freed yet.
            let bytes = unsafe { std::slice::from_raw_parts(block, layout.size()) };
            let left = bytes.iter().filter(|b| **b != 0).count();
            self.blocks.fetch_add(1, Ordering::SeqCst);
            self.left.fetch_add(left, Ordering::SeqCst);
            // SAFETY: the caller's promises are the same.
            unsafe { System.dealloc(block, layout) };
        }
    }

    #[test]
    fn a_block_is_overwritten_before_it_is_freed() {
        let alloc = Overwriting(Inspecting::default());
        let layout = Layout::array::<u8>(4097).unwrap();
        // SAFETY: allocated, grown and freed once each with its own layout.
        unsafe {
            let block = alloc.alloc(layout);
            block.write_bytes(7, 4097);
            let block = alloc.realloc(block, layout, 9000);
            assert_eq!(*block.add(4096), 7);
            assert_eq!(alloc.0.blocks.load(Ordering::SeqCst), 1, "the old block");
            block.write_bytes(7, 9000);
            alloc.dealloc(block, Layout::array::<u8>(9000).unwrap());
        }
        assert_eq!(alloc.0.blocks.load(Ordering::SeqCst), 2);
        assert_eq!(alloc.0.left.load(Ordering::SeqCst), 0);
    }
}
