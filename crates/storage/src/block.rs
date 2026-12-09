//! Block-level file access shared by the file-based backends.
//!
//! [`BlockFile`] is the only thing that differs between the buffered,
//! `O_DIRECT` and io_uring backends. Record layout, validation and caching
//! live above it, in [`crate::paged`] and [`crate::cache`].
//!
//! Contract for every transfer:
//! * `offset` is a multiple of the page size, which is a multiple of
//!   [`BlockFile::offset_alignment`];
//! * buffers are page-sized [`AlignedBuffer`]s (or larger multiples), so they
//!   satisfy [`BlockFile::memory_alignment`];
//! * `valid` is how many bytes starting at `offset` lie inside the logical
//!   file. It is a whole page except for the page holding end-of-file.

use crate::aligned::AlignedBuffer;
use crate::common::{io_err, StorageError};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// One page-sized read of a batch.
#[doc(hidden)]
pub struct ReadRequest<'a> {
    pub buf: &'a mut AlignedBuffer,
    pub offset: u64,
    pub valid: usize,
}

/// Backend-specific open options (e.g. io_uring queue depth).
pub trait IoOptions: Clone + Default + Send + Sync + std::fmt::Debug {
    /// Options used by `create_new`/`open_existing`: the defaults, with any
    /// environment overrides the backend documents. Invalid values are an
    /// error.
    fn from_env() -> Result<Self, StorageError> {
        Ok(Self::default())
    }
}

impl IoOptions for () {}

pub trait BlockFile: Send + Sync + Sized {
    type Options: IoOptions;

    #[doc(hidden)]
    fn open(path: &Path, create_new: bool, options: &Self::Options) -> Result<Self, StorageError>;
    #[doc(hidden)]
    fn options(&self) -> &Self::Options;
    /// Required alignment of file offsets and transfer lengths (1 = none).
    #[doc(hidden)]
    fn offset_alignment(&self) -> usize;
    /// Required alignment of buffer addresses.
    #[doc(hidden)]
    fn memory_alignment(&self) -> usize;
    #[doc(hidden)]
    fn label(&self) -> &str;
    #[doc(hidden)]
    fn file(&self) -> &File;

    /// Fills `buf[..valid]` from `offset`. Bytes after `valid` are unspecified.
    #[doc(hidden)]
    fn read_at(&self, buf: &mut [u8], offset: u64, valid: usize) -> Result<(), StorageError>;

    /// Reads several independent pages. The default issues them one by one.
    #[doc(hidden)]
    fn read_batch(&self, requests: &mut [ReadRequest<'_>]) -> Result<(), StorageError> {
        for r in requests.iter_mut() {
            self.read_at(r.buf, r.offset, r.valid)?;
        }
        Ok(())
    }

    /// Writes `buf[..valid]` at `offset`. `file_len` is the logical length;
    /// `offset + valid` either is aligned or equals `file_len`, and
    /// `buf.len()` covers `valid` rounded up to the offset alignment.
    #[doc(hidden)]
    fn write_at(&self, buf: &[u8], offset: u64, valid: usize, file_len: u64) -> Result<(), StorageError>;

    #[doc(hidden)]
    fn len(&self) -> Result<u64, StorageError> {
        Ok(self.file().metadata().map_err(io_err(format!("stat {}", self.label())))?.len())
    }
    #[doc(hidden)]
    fn set_len(&self, len: u64) -> Result<(), StorageError> {
        self.file().set_len(len).map_err(io_err(format!("resize {}", self.label())))
    }
    #[doc(hidden)]
    fn sync_data(&self) -> Result<(), StorageError> {
        self.file().sync_data().map_err(io_err(format!("sync {}", self.label())))
    }
}

pub(crate) fn round_up(value: usize, alignment: usize) -> usize {
    value.div_ceil(alignment) * alignment
}

pub(crate) fn label_of(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string())
}

/// Calls `transfer` until `want` bytes moved. `transfer(done)` returns the
/// byte count of one call; 0 means end-of-file.
pub(crate) fn transfer_loop(
    want: usize,
    mut transfer: impl FnMut(usize) -> io::Result<usize>,
) -> io::Result<usize> {
    let mut done = 0;
    while done < want {
        match transfer(done) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

/// Writes the aligned transfer `buf[..aligned]`, where `aligned` may run
/// past the logical end-of-file: the file is extended for the transfer and
/// cut back to `file_len` afterwards, so the on-disk format is unchanged.
pub(crate) fn write_aligned_tail(
    file: &File,
    label: &str,
    offset: u64,
    aligned: usize,
    file_len: u64,
    raw_write: impl FnOnce() -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    let end = offset.checked_add(aligned as u64).ok_or(StorageError::Overflow("write end"))?;
    if end <= file_len {
        return raw_write();
    }
    file.set_len(end).map_err(io_err(format!("extend {label} for aligned write")))?;
    let written = raw_write();
    let restored = file.set_len(file_len).map_err(io_err(format!("restore length of {label}")));
    written.and(restored)
}

/// Positional `pread`/`pwrite` on a file opened buffered or with `O_DIRECT`.
#[derive(Debug)]
pub struct PosixFile {
    file: File,
    label: String,
    direct: bool,
    offset_alignment: usize,
    memory_alignment: usize,
}

impl PosixFile {
    pub(crate) fn open(path: &Path, create_new: bool, direct: bool) -> Result<Self, StorageError> {
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        if create_new {
            options.create_new(true);
        }
        #[cfg(all(feature = "direct-io", target_os = "linux"))]
        if direct {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_DIRECT | libc::O_CLOEXEC);
        }
        #[cfg(not(all(feature = "direct-io", target_os = "linux")))]
        if direct {
            return Err(StorageError::InvalidArgument("O_DIRECT requires the direct-io feature on Linux".into()));
        }
        let file = options.open(path).map_err(io_err(format!("open {}", path.display())))?;
        let (offset_alignment, memory_alignment) = if direct {
            #[cfg(all(feature = "direct-io", target_os = "linux"))]
            {
                let a = crate::direct_io::DirectIoAlignment::discover(&file)?;
                (a.offset(), a.memory())
            }
            #[cfg(not(all(feature = "direct-io", target_os = "linux")))]
            unreachable!("rejected above")
        } else {
            (1, std::mem::align_of::<usize>())
        };
        Ok(Self { file, label: label_of(path), direct, offset_alignment, memory_alignment })
    }

    pub(crate) fn offset_alignment(&self) -> usize { self.offset_alignment }
    pub(crate) fn memory_alignment(&self) -> usize { self.memory_alignment }
    pub(crate) fn label(&self) -> &str { &self.label }
    pub(crate) fn file(&self) -> &File { &self.file }

    pub(crate) fn read_at(&self, buf: &mut [u8], offset: u64, valid: usize) -> Result<(), StorageError> {
        let want = if self.direct { round_up(valid, self.offset_alignment) } else { valid };
        let buf = &mut buf[..want];
        let done = transfer_loop(want, |done| self.file.read_at(&mut buf[done..], offset + done as u64))
            .map_err(io_err(format!("read {}", self.label)))?;
        if done < valid {
            return Err(io_err(format!("read {}", self.label))(io::Error::from(io::ErrorKind::UnexpectedEof)));
        }
        Ok(())
    }

    pub(crate) fn write_at(&self, buf: &[u8], offset: u64, valid: usize, file_len: u64) -> Result<(), StorageError> {
        if !self.direct {
            return self.file.write_all_at(&buf[..valid], offset).map_err(io_err(format!("write {}", self.label)));
        }
        let aligned = round_up(valid, self.offset_alignment);
        let buf = &buf[..aligned];
        write_aligned_tail(&self.file, &self.label, offset, aligned, file_len, || loop {
            // O_DIRECT transfers are all-or-nothing in practice; a short
            // count is reported rather than retried at an unaligned offset.
            match self.file.write_at(buf, offset) {
                Ok(n) if n == aligned => return Ok(()),
                Ok(_) => {
                    return Err(io_err(format!("write {}", self.label))(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "partial O_DIRECT write",
                    )))
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(io_err(format!("write {}", self.label))(e)),
            }
        })
    }
}

/// Implements [`BlockFile`] for a newtype over [`PosixFile`].
macro_rules! posix_block_file {
    ($name:ident, $direct:expr, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug)]
        pub struct $name(crate::block::PosixFile);

        impl crate::block::BlockFile for $name {
            type Options = ();
            fn open(path: &std::path::Path, create_new: bool, _: &()) -> Result<Self, crate::StorageError> {
                crate::block::PosixFile::open(path, create_new, $direct).map(Self)
            }
            fn options(&self) -> &() { &() }
            fn offset_alignment(&self) -> usize { self.0.offset_alignment() }
            fn memory_alignment(&self) -> usize { self.0.memory_alignment() }
            fn label(&self) -> &str { self.0.label() }
            fn file(&self) -> &std::fs::File { self.0.file() }
            fn read_at(&self, buf: &mut [u8], offset: u64, valid: usize) -> Result<(), crate::StorageError> {
                self.0.read_at(buf, offset, valid)
            }
            fn write_at(&self, buf: &[u8], offset: u64, valid: usize, file_len: u64) -> Result<(), crate::StorageError> {
                self.0.write_at(buf, offset, valid, file_len)
            }
        }
    };
}
pub(crate) use posix_block_file;

/// Sets every byte of `[start, file_len)` to `byte`, bypassing the cache.
/// The caller guarantees no cached page overlaps the range. Used to
/// initialise new adjacency slots (`0xFF` = [`crate::EMPTY_EDGE`]).
pub(crate) fn fill_to_end<F: BlockFile>(
    file: &F,
    page_size: usize,
    start: u64,
    file_len: u64,
    byte: u8,
) -> Result<(), StorageError> {
    if start >= file_len {
        return Ok(());
    }
    const CHUNK: usize = 1 << 20;
    let chunk_len = round_up(CHUNK.max(page_size), page_size);
    let page = page_size as u64;
    let mut cursor = start;
    // A partial first page keeps its existing bytes before `start`.
    let head = start % page;
    if head != 0 {
        let page_start = start - head;
        let valid = usize::try_from((file_len - page_start).min(page)).map_err(|_| StorageError::Overflow("fill page"))?;
        let mut buf = AlignedBuffer::new(page_size, file.memory_alignment())?;
        file.read_at(&mut buf, page_start, valid)?;
        buf[head as usize..valid].fill(byte);
        file.write_at(&buf, page_start, valid, file_len)?;
        cursor = page_start + valid as u64;
    }
    if cursor >= file_len {
        return Ok(());
    }
    let mut buf = AlignedBuffer::new(chunk_len, file.memory_alignment())?;
    buf.fill(byte);
    while cursor < file_len {
        let n = usize::try_from((file_len - cursor).min(chunk_len as u64)).map_err(|_| StorageError::Overflow("fill chunk"))?;
        file.write_at(&buf, cursor, n, file_len)?;
        cursor += n as u64;
    }
    Ok(())
}
