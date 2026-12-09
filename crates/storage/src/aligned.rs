//! Owned byte buffers with a caller-chosen address alignment, and a pool of
//! page-sized ones.
//!
//! Used for every cached page and every `O_DIRECT` transfer.
//!
//! Why a pool: allocated one by one, a page-sized page-aligned block costs
//! glibc two pages (it places them 8 KiB apart for 4 KiB pages), so a page
//! cache would use about twice its budget, and every miss and eviction
//! would allocate and free. [`PagePool`] carves pages from ~1 MiB slabs and
//! takes them back when their [`AlignedBuffer`] is dropped.

use crate::common::StorageError;
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::io;
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

/// An owned, zero-initialized byte buffer whose address satisfies a requested
/// alignment. The allocation is stable until this value is dropped.
pub struct AlignedBuffer {
    ptr: NonNull<u8>,
    len: usize,
    layout: Layout,
    /// Set for a page from a [`PagePool`]: dropping returns it there.
    pool: Option<Arc<PoolInner>>,
}

fn alloc_layout(layout: Layout) -> Result<NonNull<u8>, StorageError> {
    // SAFETY: callers pass a layout of non-zero size.
    NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or_else(|| StorageError::Io {
        context: "allocate aligned I/O buffer".into(),
        source: io::Error::new(io::ErrorKind::OutOfMemory, "aligned allocation failed"),
    })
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
        // The allocation is owned by this value and released with the same
        // layout in Drop.
        let ptr = alloc_layout(layout)?;
        Ok(Self { ptr, len, layout, pool: None })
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
        match self.pool.take() {
            Some(pool) => pool.give_back(self.ptr),
            // SAFETY: ptr/layout are exactly the pair returned/used at allocation.
            None => unsafe { dealloc(self.ptr.as_ptr(), self.layout) },
        }
    }
}

/// Bytes per slab, at least one page.
const SLAB_BYTES: usize = 1 << 20;

struct PoolInner {
    page: Layout,
    /// Distance between pages in a slab: the page size rounded up to the
    /// alignment, so every page is aligned.
    stride: usize,
    pages_per_slab: usize,
    /// Unused pages (addresses), ready to hand out.
    free: Mutex<Vec<usize>>,
    /// Every slab ever allocated, freed when the pool's last user goes.
    slabs: Mutex<Vec<usize>>,
    slab: Layout,
}

impl PoolInner {
    fn give_back(&self, ptr: NonNull<u8>) {
        // A poisoned lock only means another thread panicked while pushing
        // or popping an address; the Vec itself is intact.
        let mut free = self.free.lock().unwrap_or_else(|p| p.into_inner());
        free.push(ptr.as_ptr() as usize);
    }
}

impl Drop for PoolInner {
    fn drop(&mut self) {
        // Every pooled buffer holds an Arc to this pool, so none is alive.
        let slabs = self.slabs.get_mut().unwrap_or_else(|p| p.into_inner());
        for &addr in slabs.iter() {
            // SAFETY: each address was returned by alloc_zeroed(self.slab).
            unsafe { dealloc(addr as *mut u8, self.slab) };
        }
    }
}

/// Page-sized [`AlignedBuffer`]s carved from large slabs and recycled on
/// drop. Memory grows to the most pages ever alive at once and is released
/// when the pool and every buffer from it are gone. Cheap to clone.
#[derive(Clone)]
pub(crate) struct PagePool {
    inner: Arc<PoolInner>,
}

impl PagePool {
    /// Pages of `page` bytes (non-zero) at `alignment` (a power of two).
    pub(crate) fn new(page: usize, alignment: usize) -> Result<Self, StorageError> {
        if page == 0 || !alignment.is_power_of_two() {
            return Err(StorageError::InvalidArgument(format!(
                "page pool: size {page} must be non-zero and alignment {alignment} a power of two"
            )));
        }
        let page_layout = Layout::from_size_align(page, alignment)
            .map_err(|_| StorageError::Overflow("page buffer layout"))?;
        let stride = page.checked_next_multiple_of(alignment).ok_or(StorageError::Overflow("page stride"))?;
        let pages_per_slab = (SLAB_BYTES / stride).max(1);
        let slab = stride
            .checked_mul(pages_per_slab)
            .and_then(|bytes| Layout::from_size_align(bytes, alignment).ok())
            .ok_or(StorageError::Overflow("page slab layout"))?;
        Ok(Self {
            inner: Arc::new(PoolInner {
                page: page_layout,
                stride,
                pages_per_slab,
                free: Mutex::new(Vec::new()),
                slabs: Mutex::new(Vec::new()),
                slab,
            }),
        })
    }

    /// A zeroed page, recycled if one is free.
    pub(crate) fn get(&self) -> Result<AlignedBuffer, StorageError> {
        let inner = &self.inner;
        let reused = inner.free.lock().unwrap_or_else(|p| p.into_inner()).pop();
        let addr = match reused {
            Some(addr) => {
                // SAFETY: a free page is `page.size()` bytes inside a live
                // slab and owned by nobody.
                unsafe { std::ptr::write_bytes(addr as *mut u8, 0, inner.page.size()) };
                addr
            }
            None => {
                // Allocate outside the lock; a racing thread may allocate a
                // slab too, which only adds free pages.
                let slab = alloc_layout(inner.slab)?.as_ptr() as usize;
                inner.slabs.lock().unwrap_or_else(|p| p.into_inner()).push(slab);
                let mut free = inner.free.lock().unwrap_or_else(|p| p.into_inner());
                free.extend((1..inner.pages_per_slab).map(|i| slab + i * inner.stride));
                slab // fresh from alloc_zeroed: already zero
            }
        };
        Ok(AlignedBuffer {
            // SAFETY: addr is a non-null address inside a slab.
            ptr: unsafe { NonNull::new_unchecked(addr as *mut u8) },
            len: inner.page.size(),
            layout: inner.page,
            pool: Some(Arc::clone(inner)),
        })
    }

    /// Bytes of slab memory allocated so far.
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.inner.slabs.lock().unwrap_or_else(|p| p.into_inner()).len() * self.inner.slab.size()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_pages_are_aligned_zeroed_distinct_and_recycled() {
        let pool = PagePool::new(4096, 4096).unwrap();
        let mut pages: Vec<AlignedBuffer> = (0..600).map(|_| pool.get().unwrap()).collect();
        let mut addrs: Vec<usize> = pages.iter().map(|b| b.as_ptr() as usize).collect();
        assert!(addrs.iter().all(|a| a % 4096 == 0));
        addrs.sort_unstable();
        addrs.dedup();
        assert_eq!(addrs.len(), 600, "pages must not overlap");
        assert!(addrs.windows(2).all(|w| w[1] - w[0] >= 4096));
        // 600 pages of 4 KiB need three 1 MiB slabs, not 600 allocations.
        assert_eq!(pool.allocated_bytes(), 3 << 20);
        for p in &mut pages {
            assert!(p.iter().all(|&b| b == 0));
            p.fill(0xAB);
        }
        drop(pages);
        // Recycled pages come back zeroed, and no new slab is needed.
        let again: Vec<AlignedBuffer> = (0..600).map(|_| pool.get().unwrap()).collect();
        assert!(again.iter().all(|p| p.iter().all(|&b| b == 0)));
        assert_eq!(pool.allocated_bytes(), 3 << 20);
    }

    #[test]
    fn pool_outlives_its_handle_while_buffers_live() {
        let pool = PagePool::new(8192, 4096).unwrap();
        let mut page = pool.get().unwrap();
        drop(pool);
        page.fill(7); // the slab must still be allocated
        assert_eq!(page.len(), 8192);
        assert!(page.iter().all(|&b| b == 7));
    }

    #[test]
    fn pool_works_across_threads() {
        let pool = PagePool::new(4096, 512).unwrap();
        std::thread::scope(|s| {
            for t in 0..8u8 {
                let pool = pool.clone();
                s.spawn(move || {
                    for _ in 0..2000 {
                        let mut p = pool.get().unwrap();
                        assert!(p.iter().all(|&b| b == 0));
                        p.fill(t + 1);
                        assert!(p.iter().all(|&b| b == t + 1));
                    }
                });
            }
        });
        // At most 8 pages live at once: one slab suffices unless two threads
        // raced to allocate the first one.
        assert!(pool.allocated_bytes() <= 8 << 20);
    }

    #[test]
    fn pool_geometry() {
        assert!(PagePool::new(0, 4096).is_err());
        assert!(PagePool::new(4096, 3).is_err());
        // A page that is not a multiple of the alignment is still aligned.
        let pool = PagePool::new(1000, 512).unwrap();
        let pages: Vec<AlignedBuffer> = (0..50).map(|_| pool.get().unwrap()).collect();
        assert!(pages.iter().all(|p| p.len() == 1000 && p.as_ptr() as usize % 512 == 0));
    }
}
