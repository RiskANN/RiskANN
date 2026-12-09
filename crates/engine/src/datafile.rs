//! Readers for public ANN dataset files and their ground truth.
//!
//! # Vector files
//!
//! | Layout | Name contains | Content |
//! |---|---|---|
//! | big-ann "bin" | `.u8bin`, `.i8bin`, `.fbin` | `u32 n, u32 d`, then `n × d` row-major components |
//! | TEXMEX "vecs" | `.bvecs`, `.fvecs` | per vector: `i32 d`, then `d` components |
//!
//! Components are `u8`, `i8` or `f32` (little-endian) and are converted to
//! `f32`. The format is chosen from the file name, which may carry a suffix
//! after the extension (for example `base.1B.u8bin.first1M`, a prefix
//! downloaded with an HTTP range request): a "bin" file may be shorter than
//! its header says, and only the complete rows present are used.
//!
//! # Ground truth
//!
//! * big-ann (any other name): `u32 nq, u32 k`, then `nq × k` `u32` ids,
//!   then (optional) `nq × k` `f32` distances. The published files store
//!   **squared** L2 distances.
//! * `.ivecs`: per query `i32 k`, then `k` `i32` ids; distances, if needed,
//!   come from a matching `.fvecs` file.
//!
//! Ground truth for "the first N vectors" of a file refers to ids `0..N`.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Component type of a vector file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    U8,
    I8,
    F32,
}

impl Component {
    pub fn size(self) -> usize {
        match self {
            Component::U8 | Component::I8 => 1,
            Component::F32 => 4,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Component::U8 => "u8",
            Component::I8 => "i8",
            Component::F32 => "f32",
        }
    }
}

/// Row layout of a vector file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// `u32 n, u32 d` header, then rows of `d` components.
    Bin,
    /// Every row starts with its dimension as `i32`.
    Vecs,
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// Detects the format from the file name (see the module documentation).
pub fn detect_format(path: &Path) -> io::Result<(Layout, Component)> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    const TABLE: [(&str, Layout, Component); 5] = [
        (".u8bin", Layout::Bin, Component::U8),
        (".i8bin", Layout::Bin, Component::I8),
        (".fbin", Layout::Bin, Component::F32),
        (".bvecs", Layout::Vecs, Component::U8),
        (".fvecs", Layout::Vecs, Component::F32),
    ];
    TABLE
        .iter()
        .find(|(ext, _, _)| name.contains(ext))
        .map(|&(_, l, c)| (l, c))
        .ok_or_else(|| {
            invalid(format!(
                "{}: cannot tell the format; the name must contain .u8bin, .i8bin, .fbin, .bvecs or .fvecs",
                path.display()
            ))
        })
}

fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

/// An opened vector file: its format, dimension and number of rows.
#[derive(Debug, Clone)]
pub struct VectorFile {
    pub path: PathBuf,
    pub layout: Layout,
    pub component: Component,
    pub dim: usize,
    /// Complete rows present in the file.
    pub rows: u64,
    /// Rows the header declares ("bin" layout only); larger than `rows`
    /// for a prefix download.
    pub declared_rows: Option<u64>,
    pub file_bytes: u64,
}

impl VectorFile {
    pub fn open(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        let (layout, component) = detect_format(&path)?;
        let mut f = File::open(&path)?;
        let file_bytes = f.metadata()?.len();
        let (dim, rows, declared_rows) = match layout {
            Layout::Bin => {
                if file_bytes < 8 {
                    return Err(invalid(format!("{}: shorter than its 8-byte header", path.display())));
                }
                let n = read_u32(&mut f)? as u64;
                let d = read_u32(&mut f)? as usize;
                if d == 0 {
                    return Err(invalid(format!("{}: header has dimension 0", path.display())));
                }
                let row = (d * component.size()) as u64;
                ((d), n.min((file_bytes - 8) / row), Some(n))
            }
            Layout::Vecs => {
                if file_bytes < 4 {
                    return Err(invalid(format!("{}: empty", path.display())));
                }
                let d = read_u32(&mut f)? as usize;
                if d == 0 || d > 1 << 20 {
                    return Err(invalid(format!("{}: first row has dimension {d}", path.display())));
                }
                let row = 4 + (d * component.size()) as u64;
                (d, file_bytes / row, None)
            }
        };
        Ok(Self {
            path,
            layout,
            component,
            dim,
            rows,
            declared_rows,
            file_bytes,
        })
    }

    fn header_bytes(&self) -> u64 {
        match self.layout {
            Layout::Bin => 8,
            Layout::Vecs => 0,
        }
    }

    fn row_bytes(&self) -> usize {
        let data = self.dim * self.component.size();
        match self.layout {
            Layout::Bin => data,
            Layout::Vecs => 4 + data,
        }
    }

    /// Streams rows `0..count` as `f32` vectors.
    pub fn reader(&self, count: u64) -> io::Result<VectorReader> {
        if count > self.rows {
            return Err(invalid(format!(
                "{}: {} vectors requested, {} present",
                self.path.display(),
                count,
                self.rows
            )));
        }
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(self.header_bytes()))?;
        Ok(VectorReader {
            dim: self.dim,
            layout: self.layout,
            component: self.component,
            row_bytes: self.row_bytes(),
            remaining: count,
            bytes_read: self.header_bytes(),
            dropped_upto: 0,
            row: vec![0u8; self.row_bytes()],
            file: BufReader::with_capacity(READ_BUFFER, file),
        })
    }

    /// Reads rows `0..count` into memory (query files).
    pub fn read_all(&self, count: u64) -> io::Result<Vec<Vec<f32>>> {
        self.reader(count)?.collect()
    }

    /// Asks the kernel to drop this file's cached pages, so that a run
    /// reads it from the device and its pages do not take memory from the
    /// index. Advisory; a no-op where unsupported.
    pub fn drop_page_cache(&self) {
        if let Ok(f) = File::open(&self.path) {
            fadvise_dontneed(&f, 0, 0);
        }
    }
}

/// Read buffer of a [`VectorReader`].
const READ_BUFFER: usize = 4 << 20;
/// A reader drops already-consumed pages of the source file from the page
/// cache every this many bytes.
const DROP_BEHIND: u64 = 64 << 20;

/// Streams `f32` vectors from a [`VectorFile`].
pub struct VectorReader {
    file: BufReader<File>,
    dim: usize,
    layout: Layout,
    component: Component,
    row_bytes: usize,
    remaining: u64,
    bytes_read: u64,
    dropped_upto: u64,
    row: Vec<u8>,
}

impl VectorReader {
    /// Bytes consumed from the file so far (header included).
    pub fn bytes_read(&self) -> u64 {
        self.bytes_read
    }

    fn decode(&self) -> io::Result<Vec<f32>> {
        let data = match self.layout {
            Layout::Bin => &self.row[..],
            Layout::Vecs => {
                let d = u32::from_le_bytes(self.row[..4].try_into().unwrap_or_default()) as usize;
                if d != self.dim {
                    return Err(invalid(format!(
                        "row has dimension {d}, the file's first row {}",
                        self.dim
                    )));
                }
                &self.row[4..]
            }
        };
        Ok(match self.component {
            Component::U8 => data.iter().map(|&b| b as f32).collect(),
            Component::I8 => data.iter().map(|&b| b as i8 as f32).collect(),
            Component::F32 => data
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect(),
        })
    }
}

impl Iterator for VectorReader {
    type Item = io::Result<Vec<f32>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        if let Err(e) = self.file.read_exact(&mut self.row) {
            self.remaining = 0;
            return Some(Err(e));
        }
        self.bytes_read += self.row_bytes as u64;
        if self.bytes_read - self.dropped_upto >= DROP_BEHIND {
            // Everything before the BufReader's look-ahead has been decoded.
            let upto = self.bytes_read.saturating_sub(READ_BUFFER as u64);
            fadvise_dontneed(self.file.get_ref(), 0, upto);
            self.dropped_upto = self.bytes_read;
        }
        Some(self.decode())
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining as usize, Some(self.remaining as usize))
    }
}

#[cfg(target_os = "linux")]
fn fadvise_dontneed(f: &File, offset: u64, len: u64) {
    use std::os::fd::AsRawFd;
    // SAFETY: posix_fadvise only reads its integer arguments; the fd is
    // valid for the lifetime of `f`. The advice cannot affect correctness.
    unsafe {
        libc::posix_fadvise(
            f.as_raw_fd(),
            offset as libc::off_t,
            len as libc::off_t,
            libc::POSIX_FADV_DONTNEED,
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn fadvise_dontneed(_f: &File, _offset: u64, _len: u64) {}

/// Nearest neighbours of each query: ids sorted by distance, and the
/// distances if the file has them.
#[derive(Debug, Clone)]
pub struct GroundTruth {
    pub queries: usize,
    pub k: usize,
    ids: Vec<u32>,
    distances: Option<Vec<f32>>,
}

/// Distances within this of the k-th one count as ties (big-ann-benchmarks).
pub const TIE_EPSILON: f32 = 1e-6;

impl GroundTruth {
    /// Reads big-ann ground truth, or `.ivecs` ids with optional `.fvecs`
    /// distances (`distances_path`).
    pub fn read(path: &Path, distances_path: Option<&Path>) -> io::Result<Self> {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if name.to_ascii_lowercase().contains(".ivecs") {
            let (queries, k, ids) = read_vecs_u32(path)?;
            let distances = match distances_path {
                None => None,
                Some(p) => {
                    let (dq, dk, raw) = read_vecs_u32(p)?;
                    if (dq, dk) != (queries, k) {
                        return Err(invalid(format!(
                            "{}: {dq} × {dk} distances, but {queries} × {k} ids",
                            p.display()
                        )));
                    }
                    Some(raw.into_iter().map(f32::from_bits).collect())
                }
            };
            return Ok(Self { queries, k, ids, distances });
        }
        if distances_path.is_some() {
            return Err(invalid("distances come from a separate file only for .ivecs ground truth"));
        }
        let bytes = std::fs::read(path)?;
        if bytes.len() < 8 {
            return Err(invalid(format!("{}: shorter than its header", path.display())));
        }
        let nq = u32::from_le_bytes(bytes[0..4].try_into().unwrap_or_default()) as usize;
        let k = u32::from_le_bytes(bytes[4..8].try_into().unwrap_or_default()) as usize;
        let cells = nq * k;
        let has_distances = match bytes.len() - 8 {
            l if l == cells * 8 => true,
            l if l == cells * 4 => false,
            l => {
                return Err(invalid(format!(
                    "{}: {l} bytes after the header, expected {} (ids + distances) or {} (ids)",
                    path.display(),
                    cells * 8,
                    cells * 4
                )));
            }
        };
        let word = |i: usize| u32::from_le_bytes(bytes[8 + 4 * i..12 + 4 * i].try_into().unwrap_or_default());
        let ids = (0..cells).map(word).collect();
        let distances = has_distances.then(|| (cells..2 * cells).map(|i| f32::from_bits(word(i))).collect());
        Ok(Self { queries: nq, k, ids, distances })
    }

    pub fn ids(&self, query: usize) -> &[u32] {
        &self.ids[query * self.k..(query + 1) * self.k]
    }

    pub fn distances(&self, query: usize) -> Option<&[f32]> {
        self.distances
            .as_ref()
            .map(|d| &d[query * self.k..(query + 1) * self.k])
    }

    pub fn has_distances(&self) -> bool {
        self.distances.is_some()
    }

    /// Largest id referenced (to check that it fits the base prefix).
    pub fn max_id(&self) -> Option<u32> {
        self.ids.iter().copied().max()
    }

    /// The true top-`k` ids of `query`, extended by every further id whose
    /// distance is within [`TIE_EPSILON`] of the `k`-th (big-ann-benchmarks'
    /// rule; without distances, exactly `k` ids).
    pub fn with_ties(&self, query: usize, k: usize) -> &[u32] {
        let ids = self.ids(query);
        let k = k.min(ids.len());
        let Some(d) = self.distances(query) else { return &ids[..k] };
        if k == 0 {
            return &ids[..0];
        }
        let last = d[k - 1];
        let extra = d[k..].iter().take_while(|&&x| (x - last).abs() <= TIE_EPSILON).count();
        &ids[..k + extra]
    }

    /// Recall of `found` (the returned top-k ids) for `query`: with ties
    /// counted as hits (big-ann rule) and without (strict top-k overlap).
    pub fn recall(&self, query: usize, k: usize, found: &[u32]) -> (f64, f64) {
        let k = k.min(self.k).max(1);
        let tied = self.with_ties(query, k);
        let strict = &self.ids(query)[..k];
        let count = |set: &[u32]| found.iter().take(k).filter(|id| set.contains(id)).count();
        (count(tied) as f64 / k as f64, count(strict) as f64 / k as f64)
    }
}

/// Reads an `.ivecs`/`.fvecs` file as raw 32-bit words: (rows, dim, words).
fn read_vecs_u32(path: &Path) -> io::Result<(usize, usize, Vec<u32>)> {
    let bytes = std::fs::read(path)?;
    if bytes.len() < 4 {
        return Err(invalid(format!("{}: empty", path.display())));
    }
    let d = u32::from_le_bytes(bytes[0..4].try_into().unwrap_or_default()) as usize;
    let row = 4 * (d + 1);
    if d == 0 || bytes.len() % row != 0 {
        return Err(invalid(format!(
            "{}: {} bytes is not a whole number of rows of dimension {d}",
            path.display(),
            bytes.len()
        )));
    }
    let rows = bytes.len() / row;
    let mut out = Vec::with_capacity(rows * d);
    for r in bytes.chunks_exact(row) {
        if u32::from_le_bytes(r[0..4].try_into().unwrap_or_default()) as usize != d {
            return Err(invalid(format!("{}: rows of different dimensions", path.display())));
        }
        out.extend(r[4..].chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])));
    }
    Ok((rows, d, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "riskann-datafile-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    fn write(path: &Path, parts: &[&[u8]]) {
        let mut f = File::create(path).unwrap();
        for p in parts {
            f.write_all(p).unwrap();
        }
    }

    fn le(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn bin_files_of_every_component_type() {
        let u8p = tmp("a.u8bin");
        write(&u8p, &[&le(&[2, 3]), &[1, 2, 3, 250, 0, 7]]);
        let f = VectorFile::open(&u8p).unwrap();
        assert_eq!((f.dim, f.rows, f.declared_rows), (3, 2, Some(2)));
        assert_eq!(f.read_all(2).unwrap(), vec![vec![1.0, 2.0, 3.0], vec![250.0, 0.0, 7.0]]);

        let i8p = tmp("a.i8bin");
        write(&i8p, &[&le(&[1, 2]), &[0xff, 0x7f]]);
        assert_eq!(VectorFile::open(&i8p).unwrap().read_all(1).unwrap(), vec![vec![-1.0, 127.0]]);

        let fp = tmp("a.fbin");
        let vals: Vec<u8> = [1.5f32, -2.0].iter().flat_map(|x| x.to_le_bytes()).collect();
        write(&fp, &[&le(&[1, 2]), &vals]);
        assert_eq!(VectorFile::open(&fp).unwrap().read_all(1).unwrap(), vec![vec![1.5, -2.0]]);
    }

    #[test]
    fn prefix_download_uses_only_complete_rows() {
        // Header claims 1000 rows; the file holds 2 complete rows and part
        // of a third (as after a range download), under a suffixed name.
        let p = tmp("base.1B.u8bin.first2");
        write(&p, &[&le(&[1000, 4]), &[1, 2, 3, 4, 5, 6, 7, 8, 9]]);
        let f = VectorFile::open(&p).unwrap();
        assert_eq!((f.rows, f.declared_rows), (2, Some(1000)));
        assert_eq!(f.read_all(2).unwrap().len(), 2);
        assert!(f.reader(3).is_err());
        let mut r = f.reader(1).unwrap();
        assert!(r.next().unwrap().is_ok());
        assert_eq!(r.bytes_read(), 8 + 4);
        assert!(r.next().is_none());
    }

    #[test]
    fn vecs_files_and_dimension_checks() {
        let p = tmp("q.bvecs");
        write(&p, &[&le(&[2]), &[9, 8], &le(&[2]), &[7, 6]]);
        let f = VectorFile::open(&p).unwrap();
        assert_eq!((f.dim, f.rows), (2, 2));
        assert_eq!(f.read_all(2).unwrap(), vec![vec![9.0, 8.0], vec![7.0, 6.0]]);

        let bad = tmp("bad.bvecs");
        write(&bad, &[&le(&[2]), &[9, 8], &le(&[3]), &[7, 6]]);
        assert!(VectorFile::open(&bad).unwrap().read_all(2).is_err());

        assert!(VectorFile::open(tmp("x.txt")).is_err());
    }

    #[test]
    fn bigann_ground_truth_with_and_without_distances() {
        let p = tmp("gt-bin");
        // 2 queries, k = 3.
        let ids = le(&[5, 6, 7, 1, 2, 3]);
        let d: Vec<u8> = [1.0f32, 2.0, 2.0, 0.5, 0.6, 0.7].iter().flat_map(|x| x.to_le_bytes()).collect();
        write(&p, &[&le(&[2, 3]), &ids, &d]);
        let gt = GroundTruth::read(&p, None).unwrap();
        assert_eq!((gt.queries, gt.k, gt.max_id()), (2, 3, Some(7)));
        assert_eq!(gt.ids(1), &[1, 2, 3]);
        assert_eq!(gt.distances(0), Some(&[1.0, 2.0, 2.0][..]));
        // k = 2: rank 3 ties with rank 2, so 7 also counts.
        assert_eq!(gt.with_ties(0, 2), &[5, 6, 7]);
        assert_eq!(gt.recall(0, 2, &[5, 7]), (1.0, 0.5));
        assert_eq!(gt.with_ties(1, 2), &[1, 2]);

        let ids_only = tmp("gt-ibin");
        write(&ids_only, &[&le(&[1, 2]), &le(&[4, 9])]);
        let g = GroundTruth::read(&ids_only, None).unwrap();
        assert!(!g.has_distances());
        assert_eq!(g.recall(0, 2, &[9, 1]), (0.5, 0.5));

        let wrong = tmp("gt-wrong");
        write(&wrong, &[&le(&[1, 2]), &le(&[4])]);
        assert!(GroundTruth::read(&wrong, None).is_err());
    }

    #[test]
    fn ivecs_ground_truth_with_fvecs_distances() {
        let idx = tmp("idx_1M.ivecs");
        write(&idx, &[&le(&[3, 10, 11, 12]), &le(&[3, 20, 21, 22])]);
        let dis = tmp("dis_1M.fvecs");
        let row = |a: f32, b: f32, c: f32| {
            let mut v = le(&[3]);
            v.extend([a, b, c].iter().flat_map(|x| x.to_le_bytes()));
            v
        };
        write(&dis, &[&row(1.0, 1.0, 3.0), &row(1.0, 2.0, 3.0)]);
        let gt = GroundTruth::read(&idx, Some(&dis)).unwrap();
        assert_eq!((gt.queries, gt.k), (2, 3));
        assert_eq!(gt.with_ties(0, 1), &[10, 11]);
        assert_eq!(gt.with_ties(1, 1), &[20]);
        let short = tmp("dis_short.fvecs");
        write(&short, &[&row(1.0, 1.0, 3.0)]);
        assert!(GroundTruth::read(&idx, Some(&short)).is_err());
    }
}
