//! Prometheus metrics of Kellnr. Counters always count; `metrics.enabled` only
//! gates the `/metrics` endpoint.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use axum::extract::{MatchedPath, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use kellnr_common::cache_stats::{CacheCounts, CacheLookup};
use kellnr_db::MetricsSnapshot;
use kellnr_settings::UrlPathPrefix;
use prometheus_client::encoding::EncodeLabelSet;
pub use prometheus_client::encoding::prometheus_text::CONTENT_TYPE;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::{Histogram, exponential_buckets};
use prometheus_client::metrics::info::Info;
use prometheus_client::registry::{Metric, Registry};

type U64Gauge = Gauge<u64, AtomicU64>;

const KELLNR: &str = "kellnr";
const CRATESIO: &str = "cratesio";

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct OriginLabel {
    origin: &'static str,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ResultLabel {
    result: &'static str,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct OriginResultLabel {
    origin: &'static str,
    result: &'static str,
}

fn result_label(lookup: CacheLookup) -> &'static str {
    match lookup {
        CacheLookup::Hit => "hit",
        CacheLookup::Miss => "miss",
    }
}

/// Hits and misses with their lookup kind, in output order.
fn by_lookup(counts: CacheCounts) -> [(CacheLookup, u64); 2] {
    [
        (CacheLookup::Hit, counts.hits),
        (CacheLookup::Miss, counts.misses),
    ]
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct VersionLabel {
    version: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct HttpLabels {
    route: String,
    method: &'static str,
    status: u16,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct RouteLabels {
    route: String,
    method: &'static str,
}

/// Label value of an unmatched route or an unknown method.
const OTHER: &str = "other";

fn new_duration_histogram() -> Histogram {
    Histogram::new(exponential_buckets(0.005, 2.0, 12))
}

/// The metrics of Kellnr and the registry that encodes them.
#[derive(Debug)]
pub struct Metrics {
    registry: Registry,
    crates: Family<OriginLabel, U64Gauge>,
    crate_versions: Family<OriginLabel, U64Gauge>,
    crate_downloads: Family<OriginLabel, U64Gauge>,
    crates_size_bytes: U64Gauge,
    doc_queue_length: U64Gauge,
    webhook_queue_length: U64Gauge,
    users: U64Gauge,
    http_requests: Family<HttpLabels, Counter>,
    http_request_duration: Family<RouteLabels, Histogram, fn() -> Histogram>,
    proxy_cache_requests: Family<ResultLabel, Counter>,
    memory_cache_requests: Family<OriginResultLabel, Counter>,
    token_cache_requests: Family<ResultLabel, Counter>,
    render_lock: Mutex<()>,
}

/// Values that are read at scrape time and are not counted by [`Metrics`].
/// A cache count is `None` if the cache is disabled; its series are then
/// absent.
#[derive(Debug, Default)]
pub struct ScrapeValues {
    pub db: MetricsSnapshot,
    pub memory_cache_kellnr: Option<CacheCounts>,
    pub memory_cache_cratesio: Option<CacheCounts>,
    pub token_cache: Option<CacheCounts>,
}

impl Metrics {
    #[must_use]
    pub fn new(version: &str) -> Self {
        let mut registry = Registry::with_prefix("kellnr");
        registry.register(
            "build",
            "Build information of Kellnr",
            Info::new(VersionLabel {
                version: version.to_string(),
            }),
        );
        let http_request_duration =
            Family::<RouteLabels, Histogram, fn() -> Histogram>::new_with_constructor(
                new_duration_histogram,
            );
        registry.register(
            "http_request_duration_seconds",
            "Time until the response head is ready",
            http_request_duration.clone(),
        );
        let metrics = Self {
            crates: register(&mut registry, "crates", "Number of crates"),
            crate_versions: register(&mut registry, "crate_versions", "Number of crate versions"),
            crate_downloads: register(
                &mut registry,
                "crate_downloads",
                "Sum of the download counts",
            ),
            crates_size_bytes: register(
                &mut registry,
                "crates_size_bytes",
                "Sum of the sizes of all crate versions in bytes",
            ),
            doc_queue_length: register(
                &mut registry,
                "doc_queue_length",
                "Entries in the docs build queue",
            ),
            webhook_queue_length: register(
                &mut registry,
                "webhook_queue_length",
                "Webhook deliveries waiting for the first try or a retry",
            ),
            users: register(&mut registry, "users", "Number of users"),
            http_requests: register(&mut registry, "http_requests", "Finished HTTP requests"),
            http_request_duration,
            proxy_cache_requests: register(
                &mut registry,
                "proxy_cache_requests",
                "Crates.io downloads served from the storage (hit) or fetched from crates.io (miss)",
            ),
            memory_cache_requests: register(
                &mut registry,
                "memory_cache_requests",
                "Lookups of existing crate files answered by the in-memory cache (hit) or read from the storage (miss)",
            ),
            token_cache_requests: register(
                &mut registry,
                "token_cache_requests",
                "Token and basic auth lookups answered by the token cache (hit) or not (miss)",
            ),
            registry,
            render_lock: Mutex::new(()),
        };
        // Both series exist from the start: a series that appears with its
        // first increment loses that increment in Prometheus' rate().
        for lookup in [CacheLookup::Hit, CacheLookup::Miss] {
            let _ = metrics.proxy_cache_requests.get_or_create(&ResultLabel {
                result: result_label(lookup),
            });
        }
        metrics
    }

    pub fn record_proxy_cache(&self, lookup: CacheLookup) {
        let label = ResultLabel {
            result: result_label(lookup),
        };
        self.proxy_cache_requests.get_or_create(&label).inc();
    }

    /// Sets the gauges from `values` and encodes the registry in the
    /// Prometheus text format. Concurrent scrapes run one after the other, so
    /// each output holds only its own values.
    ///
    /// # Errors
    /// Fails if the registry cannot be encoded.
    pub fn render(&self, values: &ScrapeValues) -> Result<String, std::fmt::Error> {
        // The guarded data is `()`, so a poisoned lock holds nothing broken.
        let _guard = self
            .render_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let db = &values.db;
        for (origin, totals) in [(KELLNR, db.kellnr), (CRATESIO, db.cratesio)] {
            let label = OriginLabel { origin };
            self.crates.get_or_create(&label).set(totals.crates);
            self.crate_versions
                .get_or_create(&label)
                .set(totals.versions);
            self.crate_downloads
                .get_or_create(&label)
                .set(totals.downloads);
        }
        self.crates_size_bytes.set(db.crates_size_bytes);
        self.doc_queue_length.set(db.doc_queue_length);
        self.webhook_queue_length.set(db.webhook_queue_length);
        self.users.set(db.users);

        for (origin, counts) in [
            (KELLNR, values.memory_cache_kellnr),
            (CRATESIO, values.memory_cache_cratesio),
        ] {
            store_counts(&self.memory_cache_requests, counts, |lookup| {
                OriginResultLabel {
                    origin,
                    result: result_label(lookup),
                }
            });
        }
        store_counts(&self.token_cache_requests, values.token_cache, |lookup| {
            ResultLabel {
                result: result_label(lookup),
            }
        });

        let mut out = String::new();
        prometheus_client::encoding::prometheus_text::encode(&mut out, &self.registry)?;
        Ok(out)
    }
}

/// State of [`track_http_requests`].
#[derive(Clone, Debug)]
pub struct HttpMetrics {
    metrics: Arc<Metrics>,
    route_prefix: UrlPathPrefix,
}

impl HttpMetrics {
    /// `route_prefix` is the `origin.path` the router is nested under. It is
    /// removed from the route label, so the labels are the same in every
    /// installation.
    #[must_use]
    pub fn new(metrics: Arc<Metrics>, route_prefix: UrlPathPrefix) -> Self {
        Self {
            metrics,
            route_prefix,
        }
    }
}

/// Counts and times every request by route template, method and status. Raw
/// paths never become label values, so the label set stays bounded.
pub async fn track_http_requests(
    State(http): State<HttpMetrics>,
    request: Request,
    next: Next,
) -> Response {
    let labels = RouteLabels {
        route: route_label(
            request.extensions().get::<MatchedPath>(),
            &http.route_prefix,
        ),
        method: method_label(request.method()),
    };
    let start = Instant::now();

    let response = next.run(request).await;

    let elapsed = start.elapsed().as_secs_f64();
    let metrics = &http.metrics;
    metrics
        .http_request_duration
        .get_or_create(&labels)
        .observe(elapsed);
    let RouteLabels { route, method } = labels;
    metrics
        .http_requests
        .get_or_create(&HttpLabels {
            route,
            method,
            status: response.status().as_u16(),
        })
        .inc();
    response
}

fn route_label(matched: Option<&MatchedPath>, prefix: &UrlPathPrefix) -> String {
    let Some(matched) = matched.map(MatchedPath::as_str) else {
        return OTHER.to_string();
    };
    match matched.strip_prefix(prefix.as_str()) {
        Some(route) if route.starts_with('/') => route.to_string(),
        _ => matched.to_string(),
    }
}

fn method_label(method: &axum::http::Method) -> &'static str {
    use axum::http::Method;
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::PATCH => "PATCH",
        Method::OPTIONS => "OPTIONS",
        _ => OTHER,
    }
}

/// Copies the hits and misses of a cache into `family`. A disabled cache
/// (`None`) creates no series.
fn store_counts<L>(
    family: &Family<L, Counter>,
    counts: Option<CacheCounts>,
    label: impl Fn(CacheLookup) -> L,
) where
    L: Clone + std::hash::Hash + Eq,
{
    let Some(counts) = counts else { return };
    for (lookup, value) in by_lookup(counts) {
        family
            .get_or_create(&label(lookup))
            .inner()
            .store(value, Ordering::Relaxed);
    }
}

/// Registers a new metric and returns the handle that sets its value.
fn register<M: Metric + Clone + Default>(registry: &mut Registry, name: &str, help: &str) -> M {
    let metric = M::default();
    registry.register(name, help, metric.clone());
    metric
}

#[cfg(test)]
mod tests {
    use kellnr_db::OriginTotals;

    use super::*;

    #[test]
    fn render_reports_build_info_and_database_values() {
        let metrics = Metrics::new("test");
        let values = ScrapeValues {
            db: MetricsSnapshot {
                kellnr: OriginTotals {
                    crates: 2,
                    versions: 3,
                    downloads: 40,
                },
                cratesio: OriginTotals {
                    crates: 5,
                    versions: 6,
                    downloads: 70,
                },
                crates_size_bytes: 1024,
                doc_queue_length: 8,
                webhook_queue_length: 9,
                users: 10,
            },
            memory_cache_kellnr: Some(CacheCounts { hits: 7, misses: 1 }),
            memory_cache_cratesio: Some(CacheCounts { hits: 3, misses: 4 }),
            token_cache: None,
        };
        metrics.record_proxy_cache(CacheLookup::Hit);
        metrics.record_proxy_cache(CacheLookup::Hit);
        metrics.record_proxy_cache(CacheLookup::Miss);

        let output = metrics.render(&values).unwrap();

        let lines: Vec<&str> = output.lines().collect();
        for expected in [
            "kellnr_build_info{version=\"test\"} 1",
            "kellnr_crates{origin=\"kellnr\"} 2",
            "kellnr_crates{origin=\"cratesio\"} 5",
            "kellnr_crate_versions{origin=\"kellnr\"} 3",
            "kellnr_crate_versions{origin=\"cratesio\"} 6",
            "kellnr_crate_downloads{origin=\"kellnr\"} 40",
            "kellnr_crate_downloads{origin=\"cratesio\"} 70",
            "kellnr_crates_size_bytes 1024",
            "kellnr_doc_queue_length 8",
            "kellnr_webhook_queue_length 9",
            "kellnr_users 10",
            "kellnr_proxy_cache_requests_total{result=\"hit\"} 2",
            "kellnr_proxy_cache_requests_total{result=\"miss\"} 1",
            "kellnr_memory_cache_requests_total{origin=\"kellnr\",result=\"hit\"} 7",
            "kellnr_memory_cache_requests_total{origin=\"kellnr\",result=\"miss\"} 1",
            "kellnr_memory_cache_requests_total{origin=\"cratesio\",result=\"hit\"} 3",
            "kellnr_memory_cache_requests_total{origin=\"cratesio\",result=\"miss\"} 4",
        ] {
            assert!(lines.contains(&expected), "missing {expected}:\n{output}");
        }
        assert!(
            !output.contains("kellnr_token_cache_requests_total"),
            "series of a disabled cache must be absent:\n{output}"
        );
    }

    #[test]
    fn proxy_cache_series_start_at_zero() {
        // A series that appears only with its first increment loses that
        // increment in Prometheus' rate() and increase().
        let output = Metrics::new("test")
            .render(&ScrapeValues::default())
            .unwrap();

        let lines: Vec<&str> = output.lines().collect();
        for expected in [
            "kellnr_proxy_cache_requests_total{result=\"hit\"} 0",
            "kellnr_proxy_cache_requests_total{result=\"miss\"} 0",
        ] {
            assert!(lines.contains(&expected), "missing {expected}:\n{output}");
        }
    }
}
