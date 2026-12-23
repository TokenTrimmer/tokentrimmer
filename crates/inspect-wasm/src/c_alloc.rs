//! Memory for the C parsers, taken from Rust's allocator.
//!
//! The small C library that tree-sitter ships for wasm has its own allocator. It
//! assumes it owns all of the module's memory and would overwrite Rust's data.

use std::alloc::{alloc, alloc_zeroed, dealloc, realloc, Layout};
use std::ffi::c_void;
use std::ptr::null_mut;

/// Each block starts with its total size, because `free` is not told it. Also
/// the alignment, which covers every C type.
const HEADER: usize = 16;

fn layout(total: usize) -> Option<Layout> {
    Layout::from_size_align(total, HEADER).ok()
}

/// Record the block's size and step past the header.
///
/// # Safety
/// `base` is null, or a block of `total` bytes from Rust's allocator.
unsafe fn finish(base: *mut u8, total: usize) -> *mut c_void {
    if base.is_null() {
        return null_mut();
    }
    base.cast::<usize>().write(total);
    base.add(HEADER).cast()
}

unsafe extern "C" fn c_malloc(size: usize) -> *mut c_void {
    let total = size.saturating_add(HEADER);
    layout(total).map_or(null_mut(), |l| finish(alloc(l), total))
}

unsafe extern "C" fn c_calloc(count: usize, size: usize) -> *mut c_void {
    let total = count.saturating_mul(size).saturating_add(HEADER);
    layout(total).map_or(null_mut(), |l| finish(alloc_zeroed(l), total))
}

unsafe extern "C" fn c_realloc(ptr: *mut c_void, size: usize) -> *mut c_void {
    if ptr.is_null() {
        return c_malloc(size);
    }
    let base = ptr.cast::<u8>().sub(HEADER);
    let total = size.saturating_add(HEADER);
    match (layout(base.cast::<usize>().read()), layout(total)) {
        (Some(old), Some(_)) => finish(realloc(base, old, total), total),
        _ => null_mut(),
    }
}

unsafe extern "C" fn c_free(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    let base = ptr.cast::<u8>().sub(HEADER);
    if let Some(l) = layout(base.cast::<usize>().read()) {
        dealloc(base, l);
    }
}

#[cfg(target_arch = "wasm32")]
extern "C" {
    /// Tells the C library where its own heap starts.
    fn reset_heap(start: *mut c_void);
}

/// Room for the C library's own heap. The Python parser's small state is the
/// only thing that asks for it directly, and it is freed with the parser.
#[cfg(target_arch = "wasm32")]
const C_HEAP_BYTES: usize = 64 * 1024;

/// Runs when the module loads, before anything can be parsed.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn use_rust_allocator() {
    // SAFETY: nothing has been allocated by the C side yet, and the functions
    // follow the C contracts for malloc, calloc, realloc and free. The C heap
    // gets a block of its own that is never freed; it would otherwise start at
    // address 0, inside Rust's stack.
    unsafe {
        let heap = c_malloc(C_HEAP_BYTES);
        assert!(!heap.is_null(), "no memory for the parsers");
        reset_heap(heap);
        tt_inspect_core::tree_sitter::set_allocator(
            Some(c_malloc),
            Some(c_calloc),
            Some(c_realloc),
            Some(c_free),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_keep_their_contents_when_resized() {
        unsafe {
            let block = c_calloc(4, 8).cast::<u8>();
            assert_eq!(block as usize % HEADER, 0);
            assert!((0..32).all(|i| block.add(i).read() == 0));
            for i in 0..32 {
                block.add(i).write(i as u8);
            }
            let block = c_realloc(block.cast(), 100_000).cast::<u8>();
            assert!((0..32).all(|i| block.add(i).read() == i as u8));
            let block = c_realloc(block.cast(), 8).cast::<u8>();
            assert!((0..8).all(|i| block.add(i).read() == i as u8));
            c_free(block.cast());
            c_free(c_realloc(null_mut(), 8));
            c_free(null_mut());
            assert!(c_calloc(usize::MAX, 2).is_null());
        }
    }
}
