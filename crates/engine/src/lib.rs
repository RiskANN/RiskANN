//! RiskANN engine: collection lifecycle, external-ID mapping, Vamana-inspired
//! index maintenance, approximate and exact retrieval, ingestion, and
//! deterministic datasets for tests and the `riskann-bench` benchmark.
//!
//! All engine operations are synchronous.

pub mod collection;
pub mod datafile;
pub mod dataset;
pub mod error;
pub mod ingest;

pub use collection::{
    Collection, CollectionConfig, EngineStore, QueryOptions, QueryStats, SearchHit, SearchResponse,
    UpsertOutcome, VectorRecord,
};
pub use error::EngineError;
pub use ingest::{IngestOptions, IngestProgress, IngestSummary, OnError};
pub use riskann_core::distances::DistanceMetric;
pub use storage::CacheStats;

/// Limits enforced on every collection and query. Documented in the README.
pub mod limits {
    /// Largest `k` accepted by search.
    pub const MAX_K: usize = 1_000;
    /// Default `ef_search` when the client omits it: `max(k, DEFAULT_EF_SEARCH)`.
    pub const DEFAULT_EF_SEARCH: usize = 64;
    /// Largest `ef_search` accepted by search.
    pub const MAX_EF_SEARCH: usize = 4_096;
    /// Largest vector dimension.
    pub const MAX_DIM: usize = 16_384;
    /// Largest graph degree `r`.
    pub const MAX_R: usize = 256;
    /// Largest construction beam `l_build`.
    pub const MAX_L_BUILD: usize = 1_024;
    /// Accepted range for the pruning parameter `alpha`.
    pub const MIN_ALPHA: f32 = 1.0;
    pub const MAX_ALPHA: f32 = 10.0;
    /// Largest `initial_capacity` accepted at creation (storage grows later).
    pub const MAX_INITIAL_CAPACITY: u32 = 50_000_000;
    /// Largest external id, in bytes.
    pub const MAX_EXTERNAL_ID_BYTES: usize = 512;
    /// Longest accepted collection name.
    pub const MAX_COLLECTION_NAME: usize = 64;
    /// Default and maximum number of search entry points per collection.
    /// The number actually used is `min(entry_points, ceil(sqrt(n)))`.
    pub const DEFAULT_ENTRY_POINTS: usize = 64;
    pub const MAX_ENTRY_POINTS: usize = 1_024;
}
