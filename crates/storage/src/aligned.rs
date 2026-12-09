//! Owned byte buffers with a caller-chosen address alignment.
//!
//! Used for every cached page and every `O_DIRECT` transfer.

use crate::common::StorageError;
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::io;
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;

/// An owned, zero-initialized byte buffer whose address satisfies a requested
/// alignment. The allocation is stable until this value is dropped.
pub struct AlignedBuffer {
    ptr: NonNull<u8>,
    len: usize,
    layout: Layout,
}

impl AlignedBuffer {
    pub fn new(len: usize, alignment: usize) -> Result<Self, StorageError> {
        if len == 0 {
            return Err(StorageError::InvalidArgument(
                "aligned buffer length must be non-zero".into(),
            ));
        }
        if !alignment.is_power_of_two() || alignment < std::mem::align_of::<usize>() {
            return Err(StorageError::InvalidArgument(format!(
                "buffer alignment {alignment} must be a power of two and at least {}",
                std::mem::align_of::<usize>()
            )));
        }
        let layout = Layout::from_size_align(len, alignment)
            .map_err(|_| StorageError::Overflow("aligned buffer layout"))?;
        // SAFETY: layout is non-zero and valid. The returned allocation is
        // owned by this value and released with the same layout in Drop.
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) })
            .ok_or_else(|| StorageError::Io {
                context: "allocate aligned I/O buffer".into(),
                source: io::Error::new(io::ErrorKind::OutOfMemory, "aligned allocation failed"),
            })?;
        Ok(Self { ptr, len, layout })
    }

    pub fn len(&self) -> usize { self.len }
    pub fn is_empty(&self) -> bool { self.len == 0 }
    pub fn alignment(&self) -> usize { self.layout.align() }
    pub fn as_ptr(&self) -> *const u8 { self.ptr.as_ptr() }
    pub fn as_mut_ptr(&mut self) -> *mut u8 { self.ptr.as_ptr() }
}

impl Deref for AlignedBuffer {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        // SAFETY: the allocation is valid for `len` bytes for self's lifetime.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl DerefMut for AlignedBuffer {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: &mut self guarantees unique access to the allocation.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

// Moving the owned allocation between threads is safe; access remains governed
// by Rust's exclusive/shared borrowing rules.
unsafe impl Send for AlignedBuffer {}

impl Drop for AlignedBuffer {
    fn drop(&mut self) {
        // SAFETY: ptr/layout are exactly the pair returned/used at allocation.
        unsafe { dealloc(self.ptr.as_ptr(), self.layout) };
    }
}
