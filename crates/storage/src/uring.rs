//! io_uring backend.
//!
//! Page reads and writes are positional io_uring operations. Batched page
//! reads ([`PagedStore::read_vectors_batch`] and friends, and cache
//! prefetches) are submitted together, up to the configured queue depth.
//! With the `direct-io` feature the files are opened with `O_DIRECT`.
//!
//! Each file has a pool of rings (one per core, at most [`MAX_RINGS`]), so
//! threads do not queue behind one ring while it waits for the device.

use crate::block::{label_of, round_up, transfer_loop, write_aligned_tail, BlockFile, IoOptions, ReadRequest};
use crate::cache::CacheConfig;
use crate::common::{io_err, OpenReport, StorageError};
use crate::paged::PagedStore;
use io_uring::{opcode, squeue, types, IoUring};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::atomic::AtomicUsize;
use std::sync::{Mutex, MutexGuard, TryLockError};

static NEXT_RING_SLOT: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    /// Spreads threads over a file's rings.
    static RING_SLOT: usize = NEXT_RING_SLOT.fetch_add(1, Ordering::Relaxed);
}

const DEFAULT_QUEUE_DEPTH: usize = 8;
/// Most io_uring instances per file.
pub const MAX_RINGS: usize = 64;
const DEFAULT_BATCH_SIZE: usize = 8;

/// Runtime tuning for the io_uring backend.
///
/// `queue_depth` is the ring size and the most operations in flight;
/// `batch_size` caps one submission group. The effective group size is
/// `min(queue_depth, batch_size)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoUringConfig {
    queue_depth: usize,
    batch_size: usize,
}

impl Default for IoUringConfig {
    fn default() -> Self {
        Self { queue_depth: DEFAULT_QUEUE_DEPTH, batch_size: DEFAULT_BATCH_SIZE }
    }
}

impl IoOptions for IoUringConfig {
    /// Defaults, overridden by `RISKANN_URING_QUEUE_DEPTH` and
    /// `RISKANN_URING_BATCH_SIZE` when set.
    fn from_env() -> Result<Self, StorageError> {
        let get = |name: &str, default: usize| -> Result<usize, StorageError> {
            match std::env::var(name) {
                Ok(v) => v.trim().parse().map_err(|_| {
                    StorageError::InvalidArgument(format!("{name}={v:?} is not a positive integer"))
                }),
                Err(std::env::VarError::NotPresent) => Ok(default),
                Err(e) => Err(StorageError::InvalidArgument(format!("{name}: {e}"))),
            }
        };
        Self::new(
            get(Self::ENV_QUEUE_DEPTH, DEFAULT_QUEUE_DEPTH)?,
            get(Self::ENV_BATCH_SIZE, DEFAULT_BATCH_SIZE)?,
        )
    }
}

impl IoUringConfig {
    pub const ENV_QUEUE_DEPTH: &'static str = "RISKANN_URING_QUEUE_DEPTH";
    pub const ENV_BATCH_SIZE: &'static str = "RISKANN_URING_BATCH_SIZE";

    /// Both values must be greater than zero.
    pub fn new(queue_depth: usize, batch_size: usize) -> Result<Self, StorageError> {
        if queue_depth == 0 {
            return Err(StorageError::InvalidArgument("io_uring queue depth must be > 0".into()));
        }
        if batch_size == 0 {
            return Err(StorageError::InvalidArgument("io_uring batch size must be > 0".into()));
        }
        u32::try_from(queue_depth).map_err(|_| StorageError::Overflow("io_uring queue depth"))?;
        Ok(Self { queue_depth, batch_size })
    }

    pub fn queue_depth(&self) -> usize { self.queue_depth }
    pub fn batch_size(&self) -> usize { self.batch_size }

    fn submission_size(&self) -> usize {
        self.queue_depth.min(self.batch_size)
    }
}

/// A storage file with its own pool of io_uring instances.
pub struct UringFile {
    rings: Box<[Mutex<IoUring>]>,
    /// Set when a submission failed with entries possibly left in the
    /// submission queue: the ring is never submitted to again.
    broken: AtomicBool,
    file: File,
    label: String,
    config: IoUringConfig,
    direct: bool,
    offset_alignment: usize,
    memory_alignment: usize,
}

/// One positional transfer. The memory must stay valid and untouched until
/// [`UringFile::run`] returns.
struct Op {
    ptr: *mut u8,
    len: usize,
    offset: u64,
}

fn retryable(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::ResourceBusy
    )
}

impl UringFile {
    /// A ring for the calling thread: its own slot if free, else the next
    /// free one, else it waits for its own slot.
    fn lock(&self) -> Result<MutexGuard<'_, IoUring>, StorageError> {
        if self.broken.load(Ordering::Acquire) {
            return Err(io_err(format!("use io_uring for {}", self.label))(io::Error::other(
                "io_uring instance is unusable after an earlier submission failure",
            )));
        }
        let poisoned =
            || io_err(format!("lock io_uring for {}", self.label))(io::Error::other("io_uring mutex was poisoned"));
        let n = self.rings.len();
        let home = RING_SLOT.with(|slot| *slot) % n;
        for i in 0..n {
            match self.rings[(home + i) % n].try_lock() {
                Ok(guard) => return Ok(guard),
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Poisoned(_)) => return Err(poisoned()),
            }
        }
        self.rings[home].lock().map_err(|_| poisoned())
    }

    /// Submits `ops` (at most the queue depth) and returns each raw result
    /// in order. Never returns while one of them may still be in flight.
    fn run(&self, ring: &mut IoUring, ops: &[Op], write: bool) -> Result<Vec<i32>, StorageError> {
        debug_assert!(!ops.is_empty() && ops.len() <= self.config.queue_depth);
        let fd = types::Fd(self.file.as_raw_fd());
        for (i, op) in ops.iter().enumerate() {
            let len = u32::try_from(op.len).map_err(|_| StorageError::Overflow("io_uring transfer length"))?;
            let entry: squeue::Entry = if write {
                opcode::Write::new(fd, op.ptr.cast_const(), len).offset(op.offset).build()
            } else {
                opcode::Read::new(fd, op.ptr, len).offset(op.offset).build()
            };
            // SAFETY: each buffer outlives this call (caller contract), and
            // this function only returns after every entry pushed here has
            // completed, or without any of them having been submitted (the
            // ring is then marked broken and never submitted to again).
            if unsafe { ring.submission().push(&entry.user_data(i as u64)) }.is_err() {
                self.broken.store(true, Ordering::Release);
                return Err(io_err(format!("queue I/O for {}", self.label))(io::Error::other(
                    "io_uring submission queue is full",
                )));
            }
        }
        let mut submitted = 0;
        while submitted < ops.len() {
            match ring.submit() {
                Ok(n) => submitted += n,
                Err(e) if retryable(&e) => continue,
                Err(e) if submitted == 0 => {
                    self.broken.store(true, Ordering::Release);
                    return Err(io_err(format!("submit I/O for {}", self.label))(e));
                }
                Err(e) => in_flight_failure(&self.label, &e),
            }
        }
        let mut results = vec![None; ops.len()];
        let mut done = 0;
        loop {
            for cqe in ring.completion() {
                let slot = results.get_mut(cqe.user_data() as usize);
                if let Some(slot @ None) = slot {
                    *slot = Some(cqe.result());
                    done += 1;
                }
            }
            if done == ops.len() {
                break;
            }
            match ring.submit_and_wait(1) {
                Ok(_) => {}
                Err(e) if retryable(&e) => {}
                Err(e) => in_flight_failure(&self.label, &e),
            }
        }
        Ok(results.into_iter().map(|r| r.expect("every completion was reaped")).collect())
    }

    fn want(&self, valid: usize) -> usize {
        if self.direct { round_up(valid, self.offset_alignment) } else { valid }
    }

    /// Checks one read result and finishes a short read synchronously.
    fn finish_read(&self, buf: &mut [u8], offset: u64, valid: usize, result: i32) -> Result<(), StorageError> {
        let want = self.want(valid);
        let context = || format!("read {}", self.label);
        let mut done = if result < 0 {
            let e = io::Error::from_raw_os_error(-result);
            if !retryable(&e) {
                return Err(io_err(context())(e));
            }
            0
        } else {
            result as usize
        };
        if done < valid {
            let start = done;
            let buf = &mut buf[..want];
            done += transfer_loop(want - start, |more| {
                let at = start + more;
                self.file.read_at(&mut buf[at..], offset + at as u64)
            })
            .map_err(io_err(context()))?;
        }
        if done < valid {
            return Err(io_err(context())(io::Error::from(io::ErrorKind::UnexpectedEof)));
        }
        Ok(())
    }

    fn read_ops(&self, requests: &mut [(&mut [u8], u64, usize)]) -> Result<(), StorageError> {
        let mut ring = self.lock()?;
        for group in requests.chunks_mut(self.config.submission_size()) {
            let ops: Vec<Op> = group
                .iter_mut()
                .map(|(buf, offset, valid)| Op { ptr: buf.as_mut_ptr(), len: self.want(*valid), offset: *offset })
                .collect();
            let results = self.run(&mut ring, &ops, false)?;
            drop(ops);
            for ((buf, offset, valid), result) in group.iter_mut().zip(results) {
                self.finish_read(buf, *offset, *valid, result)?;
            }
        }
        Ok(())
    }
}

#[cold]
fn in_flight_failure(label: &str, e: &io::Error) -> ! {
    // Returning would free buffers the kernel may still write into.
    eprintln!("riskann storage: io_uring wait for {label} failed with I/O in flight: {e}; aborting");
    std::process::abort()
}

impl BlockFile for UringFile {
    type Options = IoUringConfig;

    fn open(path: &Path, create_new: bool, config: &IoUringConfig) -> Result<Self, StorageError> {
        let entries = u32::try_from(config.queue_depth).map_err(|_| StorageError::Overflow("io_uring queue depth"))?;
        let count = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, MAX_RINGS);
        let rings = (0..count)
            .map(|_| IoUring::new(entries).map(Mutex::new))
            .collect::<io::Result<Vec<_>>>()
            .map_err(io_err("create io_uring instance".into()))?
            .into_boxed_slice();
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        if create_new {
            options.create_new(true);
        }
        let direct = cfg!(all(feature = "direct-io", target_os = "linux"));
        #[cfg(all(feature = "direct-io", target_os = "linux"))]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_DIRECT | libc::O_CLOEXEC);
        }
        let file = options.open(path).map_err(io_err(format!("open {}", path.display())))?;
        #[cfg(all(feature = "direct-io", target_os = "linux"))]
        let (offset_alignment, memory_alignment) = {
            let a = crate::direct_io::DirectIoAlignment::discover(&file)?;
            (a.offset(), a.memory())
        };
        #[cfg(not(all(feature = "direct-io", target_os = "linux")))]
        let (offset_alignment, memory_alignment) = (1, std::mem::align_of::<usize>());
        Ok(Self {
            rings,
            broken: AtomicBool::new(false),
            file,
            label: label_of(path),
            config: *config,
            direct,
            offset_alignment,
            memory_alignment,
        })
    }

    fn options(&self) -> &IoUringConfig { &self.config }
    fn offset_alignment(&self) -> usize { self.offset_alignment }
    fn memory_alignment(&self) -> usize { self.memory_alignment }
    fn label(&self) -> &str { &self.label }
    fn file(&self) -> &File { &self.file }

    fn read_at(&self, buf: &mut [u8], offset: u64, valid: usize) -> Result<(), StorageError> {
        self.read_ops(&mut [(buf, offset, valid)])
    }

    fn read_batch(&self, requests: &mut [ReadRequest<'_>]) -> Result<(), StorageError> {
        let mut ops: Vec<(&mut [u8], u64, usize)> =
            requests.iter_mut().map(|r| (&mut r.buf[..], r.offset, r.valid)).collect();
        self.read_ops(&mut ops)
    }

    fn write_at(&self, buf: &[u8], offset: u64, valid: usize, file_len: u64) -> Result<(), StorageError> {
        let want = self.want(valid);
        let buf = &buf[..want];
        let context = || format!("write {}", self.label);
        let write_once = || -> Result<(), StorageError> {
            let mut ring = self.lock()?;
            let op = Op { ptr: buf.as_ptr().cast_mut(), len: want, offset };
            let result = self.run(&mut ring, std::slice::from_ref(&op), true)?[0];
            drop(ring);
            let done = if result < 0 {
                let e = io::Error::from_raw_os_error(-result);
                if !retryable(&e) {
                    return Err(io_err(context())(e));
                }
                0
            } else {
                result as usize
            };
            if done < want {
                if self.direct && done != 0 {
                    return Err(io_err(context())(io::Error::new(io::ErrorKind::WriteZero, "partial O_DIRECT write")));
                }
                // Finish (or retry) a short write synchronously.
                self.file.write_all_at(&buf[done..], offset + done as u64).map_err(io_err(context()))?;
            }
            Ok(())
        };
        if self.direct {
            write_aligned_tail(&self.file, &self.label, offset, want, file_len, write_once)
        } else {
            write_once()
        }
    }
}

/// io_uring backend with a bounded page cache.
pub type IoUringDiskStore = PagedStore<UringFile>;

impl PagedStore<UringFile> {
    /// Creates the files with an explicit io_uring configuration (ignoring
    /// the io_uring environment variables) and the cache configured from
    /// the environment.
    pub fn create_new_with_config(
        dir: &Path,
        dim: usize,
        r: usize,
        capacity: u32,
        config: IoUringConfig,
    ) -> Result<Self, StorageError> {
        Self::create_with(dir, dim, r, capacity, CacheConfig::from_env()?, config)
    }

    /// Opens existing files with an explicit io_uring configuration.
    pub fn open_existing_with_config(
        dir: &Path,
        dim: usize,
        r: usize,
        required_slots: u32,
        config: IoUringConfig,
    ) -> Result<(Self, OpenReport), StorageError> {
        Self::open_with(dir, dim, r, required_slots, CacheConfig::from_env()?, config)
    }

    pub fn config(&self) -> IoUringConfig { *self.io_options() }
    pub fn queue_depth(&self) -> usize { self.config().queue_depth }
    pub fn batch_size(&self) -> usize { self.config().batch_size }
}
