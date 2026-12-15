/// Totals of one crate origin (own crates or proxied crates.io crates).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OriginTotals {
    pub crates: u64,
    pub versions: u64,
    pub downloads: u64,
}

/// The database values of the metrics endpoint.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MetricsSnapshot {
    pub kellnr: OriginTotals,
    pub cratesio: OriginTotals,
    pub crates_size_bytes: u64,
    pub doc_queue_length: u64,
    pub webhook_queue_length: u64,
    pub users: u64,
}
