//! Ingestion sources, options, progress counters and the run summary.
//!
//! A source is any iterator of [`SourceItem`]s: the benchmark's synthetic
//! generator and its dataset-file readers produce them.
//!
//! # Error policy ([`OnError`])
//!
//! * `fail_fast` (default): the first invalid record stops ingestion, which
//!   is reported with its record number. Records **before** it remain
//!   indexed and are persisted (there is no rollback).
//! * `skip`: invalid records are counted as rejected (the first
//!   [`MAX_REJECTED_SAMPLES`] are reported with record numbers) and
//!   ingestion continues.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};

/// Rejected records reported per run.
pub const MAX_REJECTED_SAMPLES: usize = 20;
/// Default checkpoint interval for incremental ingestion.
pub const DEFAULT_CHECKPOINT_EVERY: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnError {
    #[default]
    FailFast,
    Skip,
}

#[derive(Debug, Clone, Copy)]
pub struct IngestOptions {
    pub on_error: OnError,
    /// Incremental mode persists metadata every `checkpoint_every` records.
    pub checkpoint_every: usize,
    /// Threads for linking the graph in an initial bulk build. `0` (the
    /// default) uses one per available core; `1` keeps the original
    /// sequential insertion. Any value above 1 uses the batch-parallel build,
    /// whose graph is identical for every thread count (but differs from the
    /// sequential one). Incremental ingestion is always sequential.
    pub build_threads: usize,
}

impl Default for IngestOptions {
    fn default() -> Self {
        Self {
            on_error: OnError::FailFast,
            checkpoint_every: DEFAULT_CHECKPOINT_EVERY,
            build_threads: 0,
        }
    }
}

/// Live counters, readable while ingestion runs.
#[derive(Debug, Default)]
pub struct IngestProgress {
    pub records_read: AtomicU64,
    pub inserted: AtomicU64,
    pub updated: AtomicU64,
    pub rejected: AtomicU64,
    pub current_line: AtomicU64,
    /// Nodes linked into the graph during an initial bulk build.
    pub nodes_linked: AtomicU64,
}

/// One record: an external id and its vector.
#[derive(Debug, Clone, Deserialize)]
pub struct IngestRecord {
    pub id: String,
    pub vector: Vec<f32>,
}

/// One item produced by an ingestion source.
#[derive(Debug)]
///
/// `line` is the 1-based position of the record in the source (a line
/// number for text sources, a row number for binary ones).
pub enum SourceItem {
    Record {
        line: u64,
        record: IngestRecord,
    },
    /// A malformed record; handled according to [`OnError`].
    Invalid {
        line: u64,
        reason: String,
    },
    /// An unrecoverable read error; always stops ingestion.
    Fatal {
        line: u64,
        reason: String,
    },
}

/// Converts in-memory records into a source (benchmarks and tests).
pub fn records_source(records: Vec<IngestRecord>) -> impl Iterator<Item = SourceItem> {
    records
        .into_iter()
        .enumerate()
        .map(|(i, record)| SourceItem::Record {
            line: i as u64 + 1,
            record,
        })
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RejectedRecord {
    pub line: u64,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum IngestMode {
    /// The collection was empty: vectors are loaded first, the medoid is
    /// chosen, then every node is linked; metadata is written once at the end.
    #[default]
    InitialBuild,
    /// The collection already had data: each record is upserted (fully
    /// linked) under the write lock; metadata is checkpointed periodically.
    Incremental,
}

/// Final outcome of an ingestion run.
#[derive(Debug, Clone, Default, Serialize)]
pub struct IngestSummary {
    pub mode: IngestMode,
    pub records_read: u64,
    pub inserted: u64,
    pub updated: u64,
    pub rejected: u64,
    pub rejected_samples: Vec<RejectedRecord>,
    /// Set when the run stopped early or failed. Client-safe text.
    pub error: Option<String>,
}

impl IngestSummary {
    pub fn is_success(&self) -> bool {
        self.error.is_none()
    }

    pub(crate) fn reject(&mut self, progress: &IngestProgress, line: u64, reason: String) {
        self.rejected += 1;
        progress.rejected.fetch_add(1, Ordering::Relaxed);
        if self.rejected_samples.len() < MAX_REJECTED_SAMPLES {
            self.rejected_samples.push(RejectedRecord { line, reason });
        }
    }

    pub(crate) fn fail(&mut self, message: String) {
        if self.error.is_none() {
            self.error = Some(message);
        }
    }
}
