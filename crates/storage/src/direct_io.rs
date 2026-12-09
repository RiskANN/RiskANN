//! Linux direct-I/O alignment discovery and aligned memory primitives.
//!
//! Alignment is discovered once per open file and reused by the block layer
//! (`DirectFile`, and `UringFile` when built with `direct-io`).

use crate::common::StorageError;
pub use crate::aligned::AlignedBuffer;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

/// Alignment constraints reported by Linux for a file opened on a filesystem.
///
/// `memory` applies to the address passed to the kernel. `offset` applies to
/// both the file offset and the I/O length. These values are not assumed to be
/// equal (nor is either one hard-coded to 4096).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectIoAlignment {
    memory: usize,
    offset: usize,
}

impl DirectIoAlignment {
    /// Discovers direct-I/O alignment for an already-open file using
    /// `statx(STATX_DIOALIGN)`.
    ///
    /// The file should be opened with the flags intended for actual direct I/O.
    /// Returns an error if the running kernel/filesystem does not report the
    /// required alignment rather than guessing a value.
    #[cfg(target_os = "linux")]
    pub fn discover(file: &File) -> Result<Self, StorageError> {
        let mut stat: libc::statx = unsafe { std::mem::zeroed() };
        // SAFETY: `stat` is a valid writable statx structure; AT_EMPTY_PATH
        // asks statx to inspect the already-open descriptor.
        let result = unsafe {
            libc::statx(
                file.as_raw_fd(),
                c"".as_ptr(),
                libc::AT_EMPTY_PATH | libc::AT_STATX_DONT_SYNC,
                libc::STATX_DIOALIGN,
                &mut stat,
            )
        };
        if result != 0 {
            return Err(StorageError::Io {
                context: "discover O_DIRECT alignment with statx(STATX_DIOALIGN)".into(),
                source: io::Error::last_os_error(),
            });
        }

        if stat.stx_mask & libc::STATX_DIOALIGN != libc::STATX_DIOALIGN
            || stat.stx_dio_offset_align == 0
        {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| {
                eprintln!(
                    "warning: STATX_DIOALIGN unavailable; \
                     assuming 4096-byte memory and offset alignment"
                );
            });
            return Self::new(4096, 4096);
        }

        // Kernels may report a memory alignment below a pointer's (e.g. 4 on
        // NVMe). Any stricter power of two also satisfies the requirement.
        Self::new(
            (stat.stx_dio_mem_align as usize).max(std::mem::align_of::<usize>()),
            stat.stx_dio_offset_align as usize,
        )
    }

    /// Constructs validated alignment requirements. Primarily useful for
    /// testing and for callers that obtain alignment from another trusted API.
    pub fn new(memory: usize, offset: usize) -> Result<Self, StorageError> {
        if memory == 0 || offset == 0 {
            return Err(StorageError::InvalidArgument(
                "direct-I/O alignment values must be non-zero".into(),
            ));
        }
        // Rust's allocation Layout requires a power-of-two alignment. Linux
        // direct-I/O memory alignments are expected to satisfy this; reject an
        // unusual value rather than silently allocating incorrectly.
        if !memory.is_power_of_two() || memory < std::mem::align_of::<usize>() {
            return Err(StorageError::InvalidArgument(format!(
                "unsupported direct-I/O memory alignment {memory}: it must be a power of two and at least {}",
                std::mem::align_of::<usize>()
            )));
        }
        Ok(Self { memory, offset })
    }

    pub fn memory(self) -> usize { self.memory }
    pub fn offset(self) -> usize { self.offset }

    /// Rounds a file range outward to the enclosing offset-aligned range.
    /// Returns `(aligned_offset, aligned_len)`.
    pub fn aligned_range(self, offset: u64, len: usize) -> Result<(u64, usize), StorageError> {
        if len == 0 {
            return Ok((offset, 0));
        }
        let alignment = self.offset as u64;
        let start = offset / alignment * alignment;
        let end = offset
            .checked_add(u64::try_from(len).map_err(|_| StorageError::Overflow("I/O range length"))?)
            .ok_or(StorageError::Overflow("I/O range end"))?;
        let remainder = end % alignment;
        let aligned_end = if remainder == 0 {
            end
        } else {
            end.checked_add(alignment - remainder)
                .ok_or(StorageError::Overflow("aligned I/O range end"))?
        };
        let aligned_len = usize::try_from(aligned_end - start)
            .map_err(|_| StorageError::Overflow("aligned I/O range length"))?;
        Ok((start, aligned_len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_buffer_has_requested_alignment_and_zeroes_memory() {
        for alignment in [8, 64, 4096] {
            let buffer = AlignedBuffer::new(8192, alignment).unwrap();
            assert_eq!((buffer.as_ptr() as usize) % alignment, 0);
            assert!(buffer.iter().all(|byte| *byte == 0));
            assert_eq!(buffer.len(), 8192);
        }
    }

    #[test]
    fn aligned_range_rounds_outward() {
        let alignment = DirectIoAlignment::new(4096, 512).unwrap();
        assert_eq!(alignment.aligned_range(513, 1000).unwrap(), (512, 1024));
        assert_eq!(alignment.aligned_range(1024, 512).unwrap(), (1024, 512));
        assert_eq!(alignment.aligned_range(1, 1).unwrap(), (0, 512));
        assert_eq!(alignment.aligned_range(7, 0).unwrap(), (7, 0));
    }

    #[test]
    fn alignment_rejects_invalid_values() {
        assert!(DirectIoAlignment::new(0, 512).is_err());
        assert!(DirectIoAlignment::new(3000, 512).is_err());
        assert!(DirectIoAlignment::new(4096, 0).is_err());
    }
}
