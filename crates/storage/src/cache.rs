//! Sharded write-back page cache over the vector and adjacency files.
//!
//! Why pages and not records: with `O_DIRECT` every transfer is a whole
//! aligned block. Caching the block means a hit costs no I/O, a record
//! write into a cached block needs no read-modify-write, and many record
//! writes to one block become one block write at write-back time.
//!
//! Policy:
//! * **Write-back.** Dirty pages are written by [`CachedFiles::write_back`]
//!   (called by `flush`, before a resize and on drop) or when evicted.
//!   Adjacent dirty pages are coalesced into one transfer.
//! * **CLOCK eviction, cold insertion.** A page enters with its reference
//!   bit clear and gets it on the next hit, so one sequential scan (exact
//!   search, entry-point selection) cannot push out pages that were used
//!   more than once.
//! * **Sharding.** Pages hash to independent mutex-protected shards. No lock
//!   is held across a read miss; two readers may both load the same page and
//!   the second copy is dropped. Writes hold the shard lock for the whole
//!   read-modify-write, so writes to different records may run concurrently
//!   (parallel graph builds) and readers never see a half-written page.
//! * **No I/O under a shard lock** (except in `flush`/`invalidate_from`).
//!   Misses, for reads and writes alike, load the page unlocked. A dirty
//!   victim is taken out of the shard as *in transit* and written back by
//!   the evicting thread after it releases the lock; a miss on an in-transit
//!   page waits for the write-back instead of reading the stale file.
//! * **Pooled buffers.** Page buffers come from a [`PagePool`] (slabs,
//!   recycled on drop) rather than one allocation each, which glibc would
//!   place two pages apart and which churned on every miss and eviction.
//! * **No stale installs.** A page loaded without the lock is installed only
//!   if that page was not written to disk meanwhile (each shard logs its
//!   recent write-backs, start and end); otherwise it is re-read. Without
//!   this, a miss racing a write and an eviction could reinstall an old copy
//!   and lose the write. The check is per page: a shard-wide counter made
//!   unrelated evictions discard prefetched pages.

use crate::aligned::{AlignedBuffer, PagePool};
use crate::block::{round_up, BlockFile, ReadRequest};
use crate::common::{CacheStats, StorageError};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

/// Page cache sizing. The cache never holds more than `capacity_bytes` of
/// page data (rounded up to one page per shard).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheConfig {
    capacity_bytes: usize,
    page_size: usize,
    shards: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            capacity_bytes: Self::DEFAULT_CAPACITY_BYTES,
            page_size: Self::DEFAULT_PAGE_SIZE,
            shards: Self::DEFAULT_SHARDS,
        }
    }
}

impl CacheConfig {
    pub const DEFAULT_CAPACITY_BYTES: usize = 256 << 20;
    pub const DEFAULT_PAGE_SIZE: usize = 4096;
    pub const DEFAULT_SHARDS: usize = 64;
    /// Cache budget in MiB, read by [`CacheConfig::from_env`].
    pub const ENV_CAPACITY_MB: &'static str = "RISKANN_CACHE_MB";
    /// Page size in bytes, read by [`CacheConfig::from_env`].
    pub const ENV_PAGE_SIZE: &'static str = "RISKANN_CACHE_PAGE_BYTES";

    /// `page_size` must be a power of two in `512..=1 MiB` (it is raised to
    /// the file's direct-I/O alignment if smaller); `shards` a power of two
    /// in `1..=4096`; `capacity_bytes` non-zero.
    pub fn new(capacity_bytes: usize, page_size: usize, shards: usize) -> Result<Self, StorageError> {
        if capacity_bytes == 0 {
            return Err(StorageError::InvalidArgument("cache capacity must be > 0".into()));
        }
        if !page_size.is_power_of_two() || !(512..=1 << 20).contains(&page_size) {
            return Err(StorageError::InvalidArgument(format!(
                "cache page size {page_size} must be a power of two between 512 and 1048576"
            )));
        }
        if !shards.is_power_of_two() || shards > 4096 {
            return Err(StorageError::InvalidArgument(format!(
                "cache shard count {shards} must be a power of two between 1 and 4096"
            )));
        }
        Ok(Self { capacity_bytes, page_size, shards })
    }

    /// Defaults, overridden by `RISKANN_CACHE_MB` and
    /// `RISKANN_CACHE_PAGE_BYTES` when set. Invalid values are an error,
    /// never silently ignored.
    pub fn from_env() -> Result<Self, StorageError> {
        let parse = |name: &str| -> Result<Option<usize>, StorageError> {
            match std::env::var(name) {
                Ok(v) => v.trim().parse::<usize>().map(Some).map_err(|_| {
                    StorageError::InvalidArgument(format!("{name}={v:?} is not a non-negative integer"))
                }),
                Err(std::env::VarError::NotPresent) => Ok(None),
                Err(e) => Err(StorageError::InvalidArgument(format!("{name}: {e}"))),
            }
        };
        let d = Self::default();
        let capacity = match parse(Self::ENV_CAPACITY_MB)? {
            Some(mb) => mb.checked_mul(1 << 20).ok_or(StorageError::Overflow("cache capacity"))?,
            None => d.capacity_bytes,
        };
        let page = parse(Self::ENV_PAGE_SIZE)?.unwrap_or(d.page_size);
        Self::new(capacity, page, d.shards)
    }

    pub fn capacity_bytes(&self) -> usize { self.capacity_bytes }
    pub fn page_size(&self) -> usize { self.page_size }
    pub fn shards(&self) -> usize { self.shards }
}

/// Page size actually used for `files`: the configured size raised to a
/// multiple of every file's offset alignment.
pub(crate) fn effective_page_size<F: BlockFile>(config: &CacheConfig, files: &[F]) -> usize {
    files.iter().fold(config.page_size, |page, f| {
        let a = f.offset_alignment().max(1);
        round_up(page.max(a), a)
    })
}

pub(crate) const VEC: usize = 0;
pub(crate) const GRAPH: usize = 1;
/// Longest coalesced write-back transfer, in pages.
const MAX_RUN_PAGES: usize = 64;
const FREE: u64 = u64::MAX;
/// Fewest pages a shard is given before the shard count is reduced.
const MIN_FRAMES_PER_SHARD: usize = 256;

#[inline]
fn key(file: usize, page_no: u64) -> u64 { (page_no << 1) | file as u64 }
#[inline]
fn split(key: u64) -> (usize, u64) { ((key & 1) as usize, key >> 1) }

struct Frame {
    key: u64,
    buf: AlignedBuffer,
    referenced: bool,
    dirty: bool,
}

#[derive(Default)]
struct Shard {
    map: HashMap<u64, usize>,
    frames: Vec<Frame>,
    free: Vec<usize>,
    hand: usize,
    /// Sequence number of the latest entry in `wb_log`.
    wb_seq: u64,
    /// Recent write-backs `(sequence, page key)`, oldest first, at most
    /// [`WB_LOG_LEN`] entries.
    wb_log: VecDeque<(u64, u64)>,
    /// Evicted dirty pages whose write-back is in progress.
    transit: Vec<u64>,
}

/// Write-backs remembered per shard for [`Shard::written_since`].
const WB_LOG_LEN: usize = 256;

impl Shard {
    /// Records that `key` is being (or was) written to its file.
    fn note_writeback(&mut self, key: u64) {
        self.wb_seq += 1;
        self.wb_log.push_back((self.wb_seq, key));
        if self.wb_log.len() > WB_LOG_LEN {
            self.wb_log.pop_front();
        }
    }

    /// Whether `key` may have been written to its file since sequence
    /// `seen` (conservatively `true` if the log no longer reaches back).
    fn written_since(&self, key: u64, seen: u64) -> bool {
        if self.wb_seq == seen {
            return false;
        }
        match self.wb_log.front() {
            Some(&(oldest, _)) if oldest <= seen + 1 => {
                self.wb_log.iter().rev().take_while(|&&(seq, _)| seq > seen).any(|&(_, k)| k == key)
            }
            _ => true,
        }
    }
}

/// A dirty page evicted under the lock, to be written back after it.
#[must_use = "an evicted dirty page must be written back with `finish_eviction`"]
struct Evicted {
    key: u64,
    buf: AlignedBuffer,
}

enum Lookup {
    Hit(usize),
    /// Being written back: wait and retry.
    Busy,
    /// Not cached; carries the shard's write-back sequence number.
    Miss(u64),
}

fn lookup(shard: &Shard, key: u64) -> Lookup {
    if let Some(&i) = shard.map.get(&key) {
        Lookup::Hit(i)
    } else if shard.transit.contains(&key) {
        Lookup::Busy
    } else {
        Lookup::Miss(shard.wb_seq)
    }
}

#[derive(Default)]
struct Counters {
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
    pages_read: AtomicU64,
    pages_written: AtomicU64,
    write_ios: AtomicU64,
    prefetched: AtomicU64,
    prefetch_batches: AtomicU64,
    read_wait_ns: AtomicU64,
    write_wait_ns: AtomicU64,
}

/// The vector and adjacency files behind one shared page cache.
pub(crate) struct CachedFiles<F: BlockFile> {
    files: [F; 2],
    /// Logical file lengths; change only through `&mut self`.
    lens: [u64; 2],
    page: usize,
    buf_align: usize,
    /// Every page buffer (cached, loading, in transit) comes from here.
    pool: PagePool,
    shards: Box<[Mutex<Shard>]>,
    shard_mask: usize,
    frames_per_shard: usize,
    stats: Counters,
    /// One bit per page: set while the page is cached. Maintained under the
    /// page's shard lock but read without it, so prefetch can skip cached
    /// pages cheaply. A stale bit only costs a redundant read or a miss.
    resident: [Vec<AtomicU64>; 2],
}

fn bitmap(len: u64, page: usize) -> Vec<AtomicU64> {
    (0..len.div_ceil(page as u64).div_ceil(64)).map(|_| AtomicU64::new(0)).collect()
}

fn lock(shard: &Mutex<Shard>) -> Result<MutexGuard<'_, Shard>, StorageError> {
    shard.lock().map_err(|_| StorageError::Io {
        context: "lock page cache shard".into(),
        source: io::Error::other("page cache mutex was poisoned by an earlier panic"),
    })
}

impl<F: BlockFile> CachedFiles<F> {
    pub(crate) fn new(files: [F; 2], lens: [u64; 2], config: &CacheConfig) -> Result<Self, StorageError> {
        let page = effective_page_size(config, &files);
        let buf_align = files
            .iter()
            .map(|f| f.memory_alignment())
            .fold(64, usize::max)
            .next_power_of_two();
        let total_frames = (config.capacity_bytes / page).max(1);
        // Each shard runs its own CLOCK over its own frames, so a small
        // cache split many ways behaves like many tiny caches (measured:
        // 1 MiB over 64 shards = 4 pages each). Keep shards large.
        let mut shards = config.shards.min((total_frames / MIN_FRAMES_PER_SHARD).max(1));
        if !shards.is_power_of_two() {
            shards = shards.next_power_of_two() / 2;
        }
        let frames_per_shard = total_frames.div_ceil(shards);
        Ok(Self {
            files,
            lens,
            page,
            buf_align,
            pool: PagePool::new(page, buf_align)?,
            shards: (0..shards).map(|_| Mutex::new(Shard::default())).collect(),
            shard_mask: shards - 1,
            frames_per_shard,
            stats: Counters::default(),
            resident: [bitmap(lens[0], page), bitmap(lens[1], page)],
        })
    }

    pub(crate) fn page_size(&self) -> usize { self.page }
    pub(crate) fn file(&self, id: usize) -> &F { &self.files[id] }

    #[inline]
    fn mark(&self, key: u64, cached: bool) {
        let (file, page) = split(key);
        if let Some(word) = self.resident[file].get((page / 64) as usize) {
            let bit = 1u64 << (page % 64);
            if cached { word.fetch_or(bit, Relaxed); } else { word.fetch_and(!bit, Relaxed); }
        }
    }

    #[inline]
    fn maybe_cached(&self, file: usize, page: u64) -> bool {
        self.resident[file].get((page / 64) as usize).is_some_and(|w| w.load(Relaxed) & (1u64 << (page % 64)) != 0)
    }

    #[inline]
    fn shard(&self, key: u64) -> &Mutex<Shard> {
        // Fibonacci hashing spreads consecutive pages over all shards.
        let h = key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32;
        &self.shards[h as usize & self.shard_mask]
    }

    fn page_valid(&self, file: usize, page_no: u64) -> usize {
        let start = page_no * self.page as u64;
        (self.lens[file] - start).min(self.page as u64) as usize
    }

    fn check_range(&self, file: usize, offset: u64, len: usize) -> Result<(), StorageError> {
        match offset.checked_add(len as u64) {
            Some(end) if end <= self.lens[file] => Ok(()),
            _ => Err(StorageError::InvalidArgument(format!(
                "range {offset}+{len} lies outside {} (length {})",
                self.files[file].label(),
                self.lens[file]
            ))),
        }
    }

    /// Splits `[offset, offset + len)` into `(page_no, offset in page, len, position)` parts.
    fn parts(&self, offset: u64, len: usize) -> impl Iterator<Item = (u64, usize, usize, usize)> + use<F> {
        let page = self.page;
        let mut pos = 0usize;
        std::iter::from_fn(move || {
            if pos >= len {
                return None;
            }
            let abs = offset + pos as u64;
            let in_page = (abs % page as u64) as usize;
            let n = (page - in_page).min(len - pos);
            let part = (abs / page as u64, in_page, n, pos);
            pos += n;
            Some(part)
        })
    }

    fn load_page(&self, file: usize, page_no: u64) -> Result<AlignedBuffer, StorageError> {
        let mut buf = self.pool.get()?;
        let t = Instant::now();
        self.files[file].read_at(&mut buf, page_no * self.page as u64, self.page_valid(file, page_no))?;
        self.stats.read_wait_ns.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
        self.stats.pages_read.fetch_add(1, Relaxed);
        Ok(buf)
    }

    fn write_frame(&self, frame: &Frame) -> Result<(), StorageError> {
        let (file, page_no) = split(frame.key);
        let valid = self.page_valid(file, page_no);
        let t = Instant::now();
        self.files[file].write_at(&frame.buf, page_no * self.page as u64, valid, self.lens[file])?;
        self.stats.write_wait_ns.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
        self.stats.pages_written.fetch_add(1, Relaxed);
        self.stats.write_ios.fetch_add(1, Relaxed);
        Ok(())
    }

    /// CLOCK: clear reference bits until an unreferenced frame comes up.
    fn pick_victim(shard: &mut Shard) -> usize {
        loop {
            let i = shard.hand;
            shard.hand = (shard.hand + 1) % shard.frames.len();
            let frame = &mut shard.frames[i];
            if frame.referenced {
                frame.referenced = false;
            } else {
                return i;
            }
        }
    }

    /// Puts `buf` in the shard as page `key`, evicting a victim when the
    /// shard is full. A dirty victim is returned (and marked in transit);
    /// the caller writes it back with [`Self::finish_eviction`] after
    /// releasing the lock.
    fn install(&self, shard: &mut Shard, key: u64, buf: AlignedBuffer, dirty: bool) -> (usize, Option<Evicted>) {
        let frame = Frame { key, buf, referenced: false, dirty };
        let mut evicted = None;
        let idx = if let Some(i) = shard.free.pop() {
            shard.frames[i] = frame;
            i
        } else if shard.frames.len() < self.frames_per_shard {
            shard.frames.push(frame);
            shard.frames.len() - 1
        } else {
            let v = Self::pick_victim(shard);
            let old = std::mem::replace(&mut shard.frames[v], frame);
            shard.map.remove(&old.key);
            self.mark(old.key, false);
            self.stats.evictions.fetch_add(1, Relaxed);
            if old.dirty {
                shard.transit.push(old.key);
                shard.note_writeback(old.key);
                evicted = Some(Evicted { key: old.key, buf: old.buf });
            }
            v
        };
        shard.map.insert(key, idx);
        self.mark(key, true);
        (idx, evicted)
    }

    /// Writes back a page evicted by [`Self::install`]; call without holding
    /// its shard lock. On failure the page is put back, dirty, so its data
    /// is never lost (the shard may then hold one frame over capacity).
    fn finish_eviction(&self, evicted: Option<Evicted>) -> Result<(), StorageError> {
        let Some(Evicted { key, buf }) = evicted else { return Ok(()) };
        let (file, page_no) = split(key);
        let t = Instant::now();
        let result = self.files[file].write_at(&buf, page_no * self.page as u64, self.page_valid(file, page_no), self.lens[file]);
        self.stats.write_wait_ns.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
        let mut s = lock(self.shard(key))?;
        s.transit.retain(|&k| k != key);
        s.note_writeback(key); // loads that overlapped the write retry
        match result {
            Ok(()) => {
                self.stats.pages_written.fetch_add(1, Relaxed);
                self.stats.write_ios.fetch_add(1, Relaxed);
                Ok(())
            }
            Err(e) => {
                // Nobody can have installed `key` while it was in transit.
                s.frames.push(Frame { key, buf, referenced: true, dirty: true });
                let idx = s.frames.len() - 1;
                s.map.insert(key, idx);
                self.mark(key, true);
                Err(e)
            }
        }
    }

    /// Copies `out.len()` bytes at `offset` of `file` into `out`.
    pub(crate) fn read(&self, file: usize, offset: u64, out: &mut [u8]) -> Result<(), StorageError> {
        self.check_range(file, offset, out.len())?;
        for (page_no, in_page, n, pos) in self.parts(offset, out.len()) {
            self.read_part(file, page_no, in_page, &mut out[pos..pos + n])?;
        }
        Ok(())
    }

    fn read_part(&self, file: usize, page_no: u64, in_page: usize, out: &mut [u8]) -> Result<(), StorageError> {
        let key = key(file, page_no);
        let shard = self.shard(key);
        let n = out.len();
        let copy_hit = |s: &mut Shard, i: usize, out: &mut [u8]| {
            let frame = &mut s.frames[i];
            frame.referenced = true;
            out.copy_from_slice(&frame.buf[in_page..in_page + n]);
        };
        loop {
            let seen_gen = {
                let mut s = lock(shard)?;
                match lookup(&s, key) {
                    Lookup::Hit(i) => {
                        copy_hit(&mut s, i, out);
                        self.stats.hits.fetch_add(1, Relaxed);
                        return Ok(());
                    }
                    Lookup::Busy => None,
                    Lookup::Miss(g) => Some(g),
                }
            };
            let Some(seen_gen) = seen_gen else {
                std::thread::yield_now();
                continue;
            };
            self.stats.misses.fetch_add(1, Relaxed);
            let buf = self.load_page(file, page_no)?;
            let evicted = {
                let mut s = lock(shard)?;
                match lookup(&s, key) {
                    // Someone installed it meanwhile; theirs may be newer.
                    Lookup::Hit(i) => {
                        copy_hit(&mut s, i, out);
                        return Ok(());
                    }
                    Lookup::Busy => continue,
                    // The file may have changed under our read.
                    Lookup::Miss(_) if s.written_since(key, seen_gen) => continue,
                    Lookup::Miss(_) => {
                        out.copy_from_slice(&buf[in_page..in_page + n]);
                        self.install(&mut s, key, buf, false).1
                    }
                }
            };
            return self.finish_eviction(evicted);
        }
    }

    /// Copies `data` to `offset` of `file`, in cache. Durable after `flush`.
    /// Safe to call concurrently; writes to the same bytes interleave at
    /// page granularity.
    pub(crate) fn write(&self, file: usize, offset: u64, data: &[u8]) -> Result<(), StorageError> {
        self.check_range(file, offset, data.len())?;
        for (page_no, in_page, n, pos) in self.parts(offset, data.len()) {
            self.write_part(file, page_no, in_page, &data[pos..pos + n])?;
        }
        Ok(())
    }

    fn write_part(&self, file: usize, page_no: u64, in_page: usize, data: &[u8]) -> Result<(), StorageError> {
        let key = key(file, page_no);
        let shard = self.shard(key);
        let n = data.len();
        let modify = |s: &mut Shard, i: usize| {
            let frame = &mut s.frames[i];
            frame.buf[in_page..in_page + n].copy_from_slice(data);
            frame.dirty = true;
            frame.referenced = true;
        };
        // A write covering the page's whole valid range needs no read.
        let whole_page = in_page == 0 && n == self.page_valid(file, page_no);
        loop {
            let seen_gen = {
                let mut s = lock(shard)?;
                match lookup(&s, key) {
                    Lookup::Hit(i) => {
                        modify(&mut s, i);
                        self.stats.hits.fetch_add(1, Relaxed);
                        return Ok(());
                    }
                    Lookup::Busy => None,
                    Lookup::Miss(g) => {
                        self.stats.misses.fetch_add(1, Relaxed);
                        if whole_page {
                            let (i, evicted) =
                                self.install(&mut s, key, self.pool.get()?, true);
                            modify(&mut s, i);
                            drop(s);
                            return self.finish_eviction(evicted);
                        }
                        Some(g)
                    }
                }
            };
            let Some(seen_gen) = seen_gen else {
                std::thread::yield_now();
                continue;
            };
            // Fetch the bytes the write must preserve, without the lock.
            let buf = self.load_page(file, page_no)?;
            let evicted = {
                let mut s = lock(shard)?;
                match lookup(&s, key) {
                    Lookup::Hit(i) => {
                        modify(&mut s, i);
                        return Ok(());
                    }
                    Lookup::Busy => continue,
                    Lookup::Miss(_) if s.written_since(key, seen_gen) => continue,
                    Lookup::Miss(_) => {
                        let (i, evicted) = self.install(&mut s, key, buf, true);
                        modify(&mut s, i);
                        evicted
                    }
                }
            };
            return self.finish_eviction(evicted);
        }
    }

    /// Loads every page overlapping `ranges` that is not cached, submitting
    /// the reads together (concurrently on io_uring; one after another on
    /// the synchronous backends, which then gain nothing but lose nothing).
    /// When everything is cached this allocates nothing.
    pub(crate) fn prefetch(
        &self,
        file: usize,
        ranges: impl IntoIterator<Item = (u64, usize)>,
    ) -> Result<(), StorageError> {
        let mut missing: Vec<u64> = Vec::new();
        for (offset, len) in ranges {
            self.check_range(file, offset, len)?;
            for (p, ..) in self.parts(offset, len) {
                if missing.last() == Some(&p) {
                    continue;
                }
                if !self.maybe_cached(file, p) {
                    missing.push(p);
                }
            }
        }
        missing.sort_unstable();
        missing.dedup();
        if missing.is_empty() {
            return Ok(());
        }
        // The bitmap is only a hint: confirm under the lock and remember each
        // shard's write-back generation (see `read_part`).
        let mut gens = Vec::with_capacity(missing.len());
        missing.retain(|&p| {
            let key = key(file, p);
            match lock(self.shard(key)).as_deref().map(|s| lookup(s, key)) {
                Ok(Lookup::Miss(g)) => {
                    gens.push(g);
                    true
                }
                // Cached, in transit (a demand read will wait), or a
                // poisoned lock (a demand read will report it).
                _ => false,
            }
        });
        if missing.is_empty() {
            return Ok(());
        }
        let mut bufs = missing
            .iter()
            .map(|_| self.pool.get())
            .collect::<Result<Vec<_>, _>>()?;
        {
            let mut requests: Vec<ReadRequest<'_>> = bufs
                .iter_mut()
                .zip(&missing)
                .map(|(buf, &p)| ReadRequest {
                    buf,
                    offset: p * self.page as u64,
                    valid: self.page_valid(file, p),
                })
                .collect();
            let t = Instant::now();
            self.files[file].read_batch(&mut requests)?;
            self.stats.read_wait_ns.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
        }
        self.stats.prefetch_batches.fetch_add(1, Relaxed);
        // Not counted as misses: the demand read that follows is a hit, and
        // the I/O it saved is visible in `prefetched` and `pages_read`.
        self.stats.pages_read.fetch_add(missing.len() as u64, Relaxed);
        self.stats.prefetched.fetch_add(missing.len() as u64, Relaxed);
        for ((buf, p), seen_gen) in bufs.into_iter().zip(missing).zip(gens) {
            let key = key(file, p);
            let evicted = {
                let mut s = lock(self.shard(key))?;
                // Skip stale, in-transit or already-installed pages; a later
                // read loads them.
                match lookup(&s, key) {
                    Lookup::Miss(_) if !s.written_since(key, seen_gen) => self.install(&mut s, key, buf, false).1,
                    _ => None,
                }
            };
            self.finish_eviction(evicted)?;
        }
        Ok(())
    }

    /// Writes every dirty page to its file, coalescing runs of adjacent
    /// pages. Does not sync. Pages stay cached and become clean.
    pub(crate) fn write_back(&self) -> Result<(), StorageError> {
        // Shards are always locked in index order here and readers hold at
        // most one lock, so this cannot deadlock.
        let mut guards = loop {
            let guards = self.shards.iter().map(lock).collect::<Result<Vec<_>, _>>()?;
            // Evictions in flight hold the only copy of their page; wait so
            // that a following sync covers them.
            if guards.iter().all(|g| g.transit.is_empty()) {
                break guards;
            }
            drop(guards);
            std::thread::yield_now();
        };
        let mut dirty: Vec<(usize, u64, usize, usize)> = Vec::new(); // (file, page, shard, frame)
        for (si, g) in guards.iter().enumerate() {
            for (fi, f) in g.frames.iter().enumerate() {
                if f.dirty && f.key != FREE {
                    let (file, page) = split(f.key);
                    dirty.push((file, page, si, fi));
                }
            }
        }
        if dirty.is_empty() {
            return Ok(());
        }
        dirty.sort_unstable();
        let mut run_buf: Option<AlignedBuffer> = None;
        let mut start = 0;
        while start < dirty.len() {
            let (file, first, ..) = dirty[start];
            let mut end = start + 1;
            while end < dirty.len()
                && end - start < MAX_RUN_PAGES
                && dirty[end].0 == file
                && dirty[end].1 == first + (end - start) as u64
            {
                end += 1;
            }
            let run = &dirty[start..end];
            for &(f, p, si, _) in run {
                guards[si].note_writeback(key(f, p));
            }
            if run.len() == 1 {
                let (_, _, si, fi) = run[0];
                self.write_frame(&guards[si].frames[fi])?;
            } else {
                if run_buf.is_none() {
                    run_buf = Some(AlignedBuffer::new(self.page * MAX_RUN_PAGES, self.buf_align)?);
                }
                let buf = run_buf.as_mut().expect("allocated above");
                for (i, &(_, _, si, fi)) in run.iter().enumerate() {
                    buf[i * self.page..(i + 1) * self.page].copy_from_slice(&guards[si].frames[fi].buf);
                }
                // Only the last page of a run can hold end-of-file.
                let last = run[run.len() - 1].1;
                let valid = (run.len() - 1) * self.page + self.page_valid(file, last);
                let t = Instant::now();
                self.files[file].write_at(buf, first * self.page as u64, valid, self.lens[file])?;
                self.stats.write_wait_ns.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
                self.stats.pages_written.fetch_add(run.len() as u64, Relaxed);
                self.stats.write_ios.fetch_add(1, Relaxed);
            }
            for &(_, _, si, fi) in run {
                guards[si].frames[fi].dirty = false;
            }
            start = end;
        }
        Ok(())
    }

    /// Writes back dirty pages, then syncs both files.
    pub(crate) fn flush(&self) -> Result<(), StorageError> {
        self.write_back()?;
        self.files[VEC].sync_data()?;
        self.files[GRAPH].sync_data()
    }

    /// Drops every cached page of `file` that overlaps `[offset, ..)`,
    /// writing dirty ones back first.
    pub(crate) fn invalidate_from(&mut self, file: usize, offset: u64) -> Result<(), StorageError> {
        let first = offset / self.page as u64;
        for si in 0..self.shards.len() {
            let mut s = lock(&self.shards[si])?;
            let s = &mut *s;
            for fi in 0..s.frames.len() {
                let k = s.frames[fi].key;
                if k == FREE {
                    continue;
                }
                let (f, p) = split(k);
                if f == file && p >= first {
                    if s.frames[fi].dirty {
                        s.note_writeback(k);
                        self.write_frame(&s.frames[fi])?;
                    }
                    s.map.remove(&k);
                    self.mark(k, false);
                    s.frames[fi].key = FREE;
                    s.frames[fi].dirty = false;
                    s.frames[fi].referenced = false;
                    s.free.push(fi);
                }
            }
        }
        Ok(())
    }

    /// Changes the logical (and on-disk) length of `file`. Callers
    /// invalidate pages past the old end first.
    pub(crate) fn set_len(&mut self, file: usize, len: u64) -> Result<(), StorageError> {
        self.files[file].set_len(len)?;
        self.lens[file] = len;
        let words = len.div_ceil(self.page as u64).div_ceil(64) as usize;
        self.resident[file].resize_with(words.max(self.resident[file].len()), || AtomicU64::new(0));
        Ok(())
    }

    pub(crate) fn stats(&self) -> CacheStats {
        let (mut resident, mut dirty) = (0, 0);
        for shard in self.shards.iter() {
            let s = match shard.lock() {
                Ok(s) => s,
                Err(p) => p.into_inner(),
            };
            resident += s.map.len();
            dirty += s.frames.iter().filter(|f| f.dirty && f.key != FREE).count();
        }
        CacheStats {
            hits: self.stats.hits.load(Relaxed),
            misses: self.stats.misses.load(Relaxed),
            evictions: self.stats.evictions.load(Relaxed),
            pages_read: self.stats.pages_read.load(Relaxed),
            pages_written: self.stats.pages_written.load(Relaxed),
            write_ios: self.stats.write_ios.load(Relaxed),
            prefetched: self.stats.prefetched.load(Relaxed),
            prefetch_batches: self.stats.prefetch_batches.load(Relaxed),
            read_wait_us: self.stats.read_wait_ns.load(Relaxed) / 1_000,
            write_wait_us: self.stats.write_wait_ns.load(Relaxed) / 1_000,
            page_size: self.page,
            capacity_pages: self.frames_per_shard * self.shards.len(),
            shards: self.shards.len(),
            resident_pages: resident,
            dirty_pages: dirty,
            buffer_bytes: self.pool.allocated_bytes(),
        }
    }
}

impl<F: BlockFile> Drop for CachedFiles<F> {
    /// Hands dirty pages to the OS so that dropping a store without `flush`
    /// keeps the previous backends' behaviour (written, not synced).
    fn drop(&mut self) {
        if let Err(e) = self.write_back() {
            eprintln!("riskann storage: writing back cached pages on close failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffered::BufferedFile;

    struct Dir(std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Two 64-page files behind a cache of `frames` 4 KiB pages in one shard.
    fn setup(frames: usize) -> (Dir, CachedFiles<BufferedFile>) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "riskann-cache-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let len = 64 * 4096u64;
        let open = |name: &str| {
            let f = BufferedFile::open(&dir.join(name), true, &()).unwrap();
            f.set_len(len).unwrap();
            f
        };
        let files = [open("a"), open("b")];
        let cfg = CacheConfig::new(frames * 4096, 4096, 1).unwrap();
        (Dir(dir), CachedFiles::new(files, [len, len], &cfg).unwrap())
    }

    fn page_bytes(fill: u8) -> Vec<u8> {
        vec![fill; 4096]
    }

    #[test]
    fn repeated_reads_cost_one_page_read() {
        let (_d, c) = setup(4);
        let mut out = [0u8; 256];
        for _ in 0..100 {
            c.read(VEC, 512, &mut out).unwrap();
        }
        let s = c.stats();
        assert_eq!((s.pages_read, s.misses, s.hits), (1, 1, 99));
    }

    #[test]
    fn full_page_writes_skip_the_read_and_flush_coalesces() {
        let (_d, c) = setup(32);
        for p in 0..16u64 {
            c.write(GRAPH, p * 4096, &page_bytes(p as u8)).unwrap();
        }
        assert_eq!(c.stats().pages_read, 0, "whole-page writes must not read");
        assert_eq!(c.stats().dirty_pages, 16);
        c.flush().unwrap();
        let s = c.stats();
        assert_eq!((s.pages_written, s.write_ios, s.dirty_pages), (16, 1, 0));
        let raw = std::fs::read(_d.0.join("b")).unwrap();
        for p in 0..16 {
            assert!(raw[p * 4096..(p + 1) * 4096].iter().all(|&b| b == p as u8));
        }
    }

    #[test]
    fn partial_write_preserves_the_rest_of_the_page() {
        let (_d, c) = setup(2);
        c.write(VEC, 0, &page_bytes(7)).unwrap();
        c.flush().unwrap();
        // Evict page 0, then patch 4 bytes of it. Its reference bit (set by
        // the write) buys it one CLOCK pass, so it takes three other pages.
        let mut tmp = [0u8; 1];
        for p in 1..=3u64 {
            c.read(VEC, p * 4096, &mut tmp).unwrap();
        }
        assert_eq!(c.stats().evictions, 2);
        let before = c.stats().pages_read;
        c.write(VEC, 100, &[1, 2, 3, 4]).unwrap();
        assert_eq!(c.stats().pages_read, before + 1, "a partial write reads the page once");
        let mut page = vec![0u8; 4096];
        c.read(VEC, 0, &mut page).unwrap();
        assert_eq!(&page[100..104], &[1, 2, 3, 4]);
        assert!(page[..100].iter().chain(&page[104..]).all(|&b| b == 7));
    }

    #[test]
    fn a_page_used_twice_survives_a_cold_scan_shorter_than_the_cache() {
        let (_d, c) = setup(4);
        let mut b = [0u8; 1];
        c.read(VEC, 0, &mut b).unwrap();
        c.read(VEC, 0, &mut b).unwrap(); // hot: reference bit set
        for p in 1..=6u64 {
            c.read(VEC, p * 4096, &mut b).unwrap(); // cold scan, 3 evictions
        }
        let hits = c.stats().hits;
        c.read(VEC, 0, &mut b).unwrap();
        assert_eq!(c.stats().hits, hits + 1, "hot page was evicted by the scan");
    }

    #[test]
    fn dirty_victims_are_written_before_reuse() {
        let (_d, c) = setup(1);
        c.write(VEC, 0, &page_bytes(1)).unwrap();
        c.write(VEC, 4096, &page_bytes(2)).unwrap(); // evicts dirty page 0
        assert_eq!(c.stats().evictions, 1);
        let raw = std::fs::read(_d.0.join("a")).unwrap();
        assert!(raw[..4096].iter().all(|&b| b == 1));
        let mut out = vec![0u8; 4096];
        c.read(VEC, 0, &mut out).unwrap();
        assert!(out.iter().all(|&b| b == 1));
    }

    #[test]
    fn residency_bits_follow_install_and_eviction() {
        let (_d, mut c) = setup(1);
        let mut b = [0u8; 1];
        c.read(VEC, 0, &mut b).unwrap();
        assert!(c.maybe_cached(VEC, 0));
        c.read(VEC, 4096, &mut b).unwrap(); // evicts page 0
        assert!(!c.maybe_cached(VEC, 0) && c.maybe_cached(VEC, 1));
        c.invalidate_from(VEC, 0).unwrap();
        assert!(!c.maybe_cached(VEC, 1));
        c.set_len(VEC, 200 * 4096).unwrap();
        c.prefetch(VEC, [(150 * 4096, 8)]).unwrap();
        assert!(c.maybe_cached(VEC, 150));
    }

    #[test]
    fn writeback_log_is_per_page_and_conservative_when_full() {
        let mut s = Shard::default();
        let seen = s.wb_seq;
        s.note_writeback(key(VEC, 1));
        assert!(s.written_since(key(VEC, 1), seen));
        assert!(!s.written_since(key(VEC, 2), seen), "an unrelated page must not count");
        assert!(!s.written_since(key(VEC, 1), s.wb_seq));
        let seen = s.wb_seq;
        for p in 10..10 + WB_LOG_LEN as u64 + 1 {
            s.note_writeback(key(VEC, p));
        }
        assert!(s.written_since(key(VEC, 2), seen), "log wrapped: must assume written");
    }

    #[test]
    fn shard_count_scales_with_capacity() {
        let (_d, c) = setup(256);
        assert_eq!((c.stats().shards, c.stats().capacity_pages), (1, 256));
        let files = [
            BufferedFile::open(&_d.0.join("c"), true, &()).unwrap(),
            BufferedFile::open(&_d.0.join("d"), true, &()).unwrap(),
        ];
        let big = CachedFiles::new(files, [0, 0], &CacheConfig::default()).unwrap();
        let s = big.stats();
        assert_eq!((s.shards, s.capacity_pages), (64, (256 << 20) / 4096));
    }

    #[test]
    fn config_validation_and_env() {
        assert!(CacheConfig::new(0, 4096, 1).is_err());
        assert!(CacheConfig::new(1, 3000, 1).is_err());
        assert!(CacheConfig::new(1, 4096, 3).is_err());
        assert_eq!(CacheConfig::default().capacity_bytes(), 256 << 20);
    }
}
