use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use kellnr_common::cache_stats::CacheLookup;
use kellnr_common::original_name::OriginalName;
use kellnr_common::version::Version;
use kellnr_cratesio_sync::cratesio_downloader::{download_crate, has_checksum};
use kellnr_cratesio_sync::{CratesioSync, SyncSource};
use kellnr_db::DbProvider;
use kellnr_db::provider::CratesioVersionMeta;
use kellnr_filter::{CrateInfo, KnownLicense, KnownPubtime};
use kellnr_http::error::{ApiResult, PlainTextError};
use kellnr_http::state::{AppState, ProxyClientState, SettingsState};
use kellnr_storage::cratesio_crate_storage::CratesIoCrateStorage;
use kellnr_storage::storage_error::StorageError;
use reqwest::Url;
use tracing::{error, trace, warn};

use crate::registry_error::RegistryError;
use crate::search_params::SearchParams;

/// Middleware that checks if the crates.io proxy is enabled.
/// If not, a 404 is returned.
pub async fn cratesio_enabled(
    State(settings): SettingsState,
    request: Request,
    next: Next,
) -> ApiResult<Response> {
    if settings.proxy.enabled {
        Ok(next.run(request).await)
    } else {
        Err(StatusCode::NOT_FOUND.into())
    }
}

/// Search crates.io
///
/// Proxies search requests to crates.io and returns the results.
#[utoipa::path(
    get,
    path = "/",
    tag = "cratesio",
    params(
        ("q" = String, Query, description = "Search query"),
        ("per_page" = Option<u32>, Query, description = "Results per page")
    ),
    responses(
        (status = 200, description = "Search results from crates.io"),
        (status = 404, description = "Crates.io proxy disabled"),
        (status = 502, description = "Crates.io search failed")
    ),
    security(("cargo_token" = []))
)]
pub async fn search(
    State(proxy_client): ProxyClientState,
    State(settings): SettingsState,
    params: SearchParams,
) -> ApiResult<String> {
    let url = Url::parse_with_params(
        settings.proxy.api.as_str(),
        &[
            ("q", params.q.as_str()),
            ("per_page", &params.per_page.0.to_string()),
        ],
    )
    .map_err(RegistryError::UrlParseError)?;

    let response = proxy_client
        .get(url)
        .send()
        .await
        .map_err(RegistryError::RequestError)?;
    if !response.status().is_success() {
        return Err(RegistryError::UpstreamStatus(response.status()).into());
    }

    let body = response.text().await.map_err(RegistryError::RequestError)?;

    Ok(body)
}

/// Download a crate from crates.io
///
/// Downloads and caches a crate from crates.io. Returns the cached version
/// if available.
#[utoipa::path(
    get,
    path = "/dl/{package}/{version}/download",
    tag = "cratesio",
    params(
        ("package" = String, Path, description = "Package name"),
        ("version" = String, Path, description = "Package version")
    ),
    responses(
        (status = 200, description = "Crate archive", content_type = "application/octet-stream"),
        (status = 400, description = "Invalid package name or version"),
        (status = 403, description = "Download denied by a crates.io filter, e.g. the license filter or the minimum release age"),
        (status = 404, description = "Crate not found, proxy disabled, or version missing from the index while a minimum release age applies"),
        (status = 422, description = "Failed to save crate"),
        (status = 502, description = "Crate from crates.io does not match the index checksum")
    ),
    security(("cargo_token" = []))
)]
pub async fn download(
    State(state): AppState,
    Path((name, version)): Path<(OriginalName, Version)>,
) -> ApiResult<Response> {
    trace!("Downloading crate: {name} ({version})");

    let canonical_name = name.to_canonical();
    let filters = &state.download_filters.cratesio;
    let cached = state
        .cratesio_storage
        .get(&name, &version)
        .await
        .map_err(|e| storage_read_failed(&name, &version, &e))?;

    // The license and the publish time are only needed if a filter needs
    // them, the checksum only to verify a crate that is not cached yet. Other
    // cache hits need no database query.
    let uses_license = filters.needs_license(&name);
    let known_license = if uses_license {
        filters.licenses().get(&canonical_name, &version)
    } else {
        None
    };
    let need_license = uses_license && known_license.is_none();
    let uses_pubtime = filters.needs_pubtime(&name);
    let known_pubtime = if uses_pubtime {
        filters.pubtimes().get(&canonical_name, &version)
    } else {
        None
    };
    let need_pubtime = uses_pubtime && known_pubtime.is_none();
    let meta = if cached.is_none() || need_license || need_pubtime {
        synced_version_meta(
            &state.db,
            &state.cratesio_sync,
            &name,
            &version,
            need_license,
        )
        .await?
    } else {
        None
    };

    // Checked on cache hits too, as the policy may have changed since the
    // crate was cached, and so that a pinned version cannot bypass the index
    // filters.
    if !filters.is_empty() {
        let pubtime = if let Some(known) = known_pubtime {
            known.into_pubtime()
        } else if need_pubtime {
            // Its age cannot be checked, and a version that is not synced yet
            // must not bypass the minimum release age.
            let Some(meta) = &meta else {
                warn!(
                    "Download of {name}@{version} denied, its publish time is unknown as the version is not in the crates.io index"
                );
                return Err(StatusCode::NOT_FOUND.into());
            };
            let known = KnownPubtime::from(meta.pubtime);
            filters.pubtimes().insert(&canonical_name, &version, known);
            known.into_pubtime()
        } else {
            None
        };
        let license = match known_license {
            Some(known) => known.into_license(),
            None if !uses_license => None,
            None => meta
                .as_ref()
                .and_then(|m| m.license.clone())
                .inspect(|license| {
                    // Only fetched licenses are remembered, a missing one is
                    // fetched again on the next download. A version without a
                    // license is stored as `UNKNOWN_LICENSE`, which is a license
                    // here.
                    filters.licenses().insert(
                        &canonical_name,
                        &version,
                        KnownLicense::Declared(license.clone()),
                    );
                }),
        };
        let krate = CrateInfo {
            name: &name,
            version: &version,
            license: license.as_deref(),
            pubtime,
        };
        if let Some(message) = filters.check(&krate).deny_message(&krate) {
            warn!("{message}");
            return Ok(PlainTextError::new(StatusCode::FORBIDDEN, message).into_response());
        }
    }

    let file = if let Some(file) = cached {
        state.metrics.record_proxy_cache(CacheLookup::Hit);
        file
    } else {
        state.metrics.record_proxy_cache(CacheLookup::Miss);
        let url = state.settings.proxy.download_url().map_err(|e| {
            error!("Invalid proxy.url: {e}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
        let crate_data = download_crate(&state.proxy_client, &name, &version.to_string(), &url)
            .await
            .map_err(StatusCode::from)?;

        let cksum = meta.as_ref().map(|m| m.cksum.as_str());
        if is_verified_upstream_crate(&name, &version, cksum, &crate_data)? {
            cache_crate(&state.cratesio_storage, &name, &version, crate_data).await?
        } else {
            Bytes::copy_from_slice(&crate_data)
        }
    };

    // Count ALL downloads (both cache hits and upstream fetches)
    state
        .download_counter
        .increment_cached_and_maybe_flush(canonical_name, version.clone())
        .await;

    Ok(file.into_response())
}

/// Checksum, license and publish time of the version from the cached index.
/// If the version is not cached, the crate is synced from crates.io first, or
/// the running sync of it is awaited, so a cold download can be verified and
/// cached right away. The sync fetches the licenses the filters need. A
/// needed license that is still missing from a cached version is fetched
/// alone, without the index. A missing publish time causes no sync, as a sync
/// does not add it to a cached version.
async fn synced_version_meta(
    db: &Arc<dyn DbProvider>,
    sync: &CratesioSync,
    name: &OriginalName,
    version: &Version,
    need_license: bool,
) -> Result<Option<CratesioVersionMeta>, StatusCode> {
    let get_meta = || async {
        db.get_cratesio_version_meta(&name.to_canonical(), version)
            .await
            .map_err(|e| {
                error!("Could not get crates.io metadata for {name} ({version}): {e}");
                StatusCode::INTERNAL_SERVER_ERROR
            })
    };

    let Some(mut meta) = get_meta().await? else {
        trace!("Syncing {name} from crates.io, {version} is not cached");
        sync.sync(name, SyncSource::Fetch).await;
        return get_meta().await;
    };
    if need_license && meta.license.is_none() {
        trace!("Fetching the license of {name}@{version} from crates.io");
        meta.license = sync.fetch_license(name, version).await;
    }
    Ok(Some(meta))
}

/// Check a crate downloaded from crates.io against the checksum of the cached
/// crates.io index. Returns `Ok(true)` if the crate matches and may be cached
/// and `Ok(false)` if no checksum is known. A mismatch is an error, as the
/// upstream or the connection to it is not trustworthy.
///
/// Without a known checksum, which happens if the index could not be synced
/// from crates.io, the crate is served but not cached. Cargo verifies it
/// against the index it received.
fn is_verified_upstream_crate(
    name: &OriginalName,
    version: &Version,
    cksum: Option<&str>,
    crate_data: &[u8],
) -> Result<bool, StatusCode> {
    match cksum {
        Some(cksum) if has_checksum(crate_data, cksum) => Ok(true),
        Some(_) => {
            error!("Checksum mismatch for crate {name} ({version}) downloaded from crates.io");
            Err(StatusCode::BAD_GATEWAY)
        }
        None => {
            warn!(
                "No crates.io index checksum known for {name} ({version}), serving the crate without caching it"
            );
            Ok(false)
        }
    }
}

fn storage_read_failed(name: &OriginalName, version: &Version, e: &StorageError) -> StatusCode {
    error!("Failed to read crate {name} ({version}) from the crates.io cache: {e}");
    StatusCode::INTERNAL_SERVER_ERROR
}

async fn cache_crate(
    crate_storage: &CratesIoCrateStorage,
    name: &OriginalName,
    version: &Version,
    crate_data: Bytes,
) -> Result<Bytes, StatusCode> {
    match crate_storage.put(name, version, crate_data).await {
        Ok(_) => crate_storage
            .get(name, version)
            .await
            .map_err(|e| storage_read_failed(name, version, &e))?
            .ok_or(StatusCode::NOT_FOUND),
        Err(StorageError::CrateExists(_, _)) => {
            trace!("Crate cache population raced for {name} ({version}); using the cached copy");
            let cached = crate_storage
                .get(name, version)
                .await
                .map_err(|e| storage_read_failed(name, version, &e))?;
            cached.ok_or_else(|| {
                error!(
                    "Crate {name} ({version}) already existed after a cache race but could not be read afterward"
                );
                StatusCode::UNPROCESSABLE_ENTITY
            })
        }
        Err(error) => {
            error!("Failed to save crate to disk: {error}");
            Err(StatusCode::UNPROCESSABLE_ENTITY)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use axum::body::Body;
    use axum::extract::Path as AxumPath;
    use axum::http::{Request, header};
    use axum::routing::get;
    use axum::{Router, middleware};
    use http_body_util::BodyExt;
    use kellnr_common::index_metadata::IndexMetadata;
    use kellnr_cratesio_sync::SyncConfig;
    use kellnr_db::test_utils::test_drop_table;
    use kellnr_filter::DownloadFilters;
    use kellnr_http::metrics::{Metrics, ScrapeValues};
    use kellnr_http::state::AppStateData;
    use kellnr_http::test_support::{TestServer, closed_port_url};
    use kellnr_settings::{CratesioFilter, LicenseUnknown, Settings};
    use kellnr_storage::cached_crate_storage::DynStorage;
    use kellnr_storage::fs_storage::FSStorage;
    use kellnr_storage::object_storage::MemoryStorage;
    use kellnr_test_db::TestDb;
    use tower::ServiceExt;

    use super::*;

    const UPSTREAM_CRATE: &[u8] = b"upstream crate bytes";

    async fn search_status(api: &str) -> StatusCode {
        let mut settings = Settings::default();
        settings.proxy.api = Url::parse(api).unwrap();
        let state = AppStateData {
            settings: settings.into(),
            proxy_client: reqwest::Client::new(),
            ..kellnr_http::test_support::test_state()
        };
        let app = Router::new().route("/", get(search)).with_state(state);

        app.oneshot(Request::get("/?q=foo").body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn search_failing_upstream_is_bad_gateway() {
        let upstream = TestServer::start(Router::new().route(
            "/api",
            get(|| async { (StatusCode::TOO_MANY_REQUESTS, "slow down") }),
        ))
        .await;

        assert_eq!(
            StatusCode::BAD_GATEWAY,
            search_status(&upstream.url("/api")).await
        );
    }

    #[tokio::test]
    async fn search_unreachable_upstream_is_bad_gateway() {
        assert_eq!(
            StatusCode::BAD_GATEWAY,
            search_status(&closed_port_url().await).await
        );
    }

    /// Versions of the crate "upstream" on the fake crates.io: the version,
    /// its license and whether the index checksum matches `UPSTREAM_CRATE`.
    const VERSIONS: &[(&str, Option<&str>, bool)] = &[
        ("1.0.0", Some("MIT OR Apache-2.0"), true),
        ("1.1.0", Some("GPL-3.0-only"), true),
        ("1.2.0", None, true),
        ("1.3.0", Some("MIT"), false),
    ];

    #[derive(Default)]
    struct Upstream {
        api_down: AtomicBool,
        api_calls: AtomicUsize,
        index_calls: AtomicUsize,
    }

    fn index_line(vers: &str, matches: bool) -> String {
        let cksum = if matches {
            sha256::digest(UPSTREAM_CRATE)
        } else {
            sha256::digest(b"something else".as_slice())
        };
        format!(
            r#"{{"name":"upstream","vers":"{vers}","deps":[],"cksum":"{cksum}","features":{{}},"yanked":false}}"#
        )
    }

    fn api_body() -> String {
        let versions: Vec<_> = VERSIONS
            .iter()
            .map(|(vers, license, _)| serde_json::json!({"num": vers, "license": license}))
            .collect();
        serde_json::json!({"crate": {"description": "upstream"}, "versions": versions}).to_string()
    }

    /// The answer of the API for a single version.
    fn api_version_body(version: &str) -> Option<String> {
        VERSIONS
            .iter()
            .find(|(vers, _, _)| *vers == version)
            .map(|(vers, license, _)| {
                serde_json::json!({"version": {"num": vers, "license": license}}).to_string()
            })
    }

    /// A fake crates.io with a sparse index, an API and downloads. Only the
    /// crate "upstream" exists in the index. Downloads exist for every crate,
    /// except for version 99.x and the crate `does_not_exist`.
    async fn fake_cratesio(upstream: Arc<Upstream>) -> TestServer {
        let index_upstream = upstream.clone();
        let version_upstream = upstream.clone();
        let api = move || {
            let upstream = upstream.clone();
            async move {
                upstream.api_calls.fetch_add(1, Ordering::SeqCst);
                if upstream.api_down.load(Ordering::SeqCst) {
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                } else {
                    api_body().into_response()
                }
            }
        };
        let app = Router::new()
            .route(
                "/index/{a}/{b}/{name}",
                get(
                    move |AxumPath((_, _, name)): AxumPath<(String, String, String)>| {
                        let upstream = index_upstream.clone();
                        async move {
                            upstream.index_calls.fetch_add(1, Ordering::SeqCst);
                            // Slow, so concurrent downloads overlap
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                            if name != "upstream" {
                                return StatusCode::NOT_FOUND.into_response();
                            }
                            let index: Vec<_> = VERSIONS
                                .iter()
                                .map(|(vers, _, matches)| index_line(vers, *matches))
                                .collect();
                            ([(header::ETAG, "etag")], index.join("\n")).into_response()
                        }
                    },
                ),
            )
            .route("/api/{name}", get(api.clone()))
            // All versions, also if only some are requested
            .route("/api/{name}/versions", get(api))
            .route(
                "/api/{name}/{version}",
                get(
                    move |AxumPath((_, version)): AxumPath<(String, String)>| async move {
                        version_upstream.api_calls.fetch_add(1, Ordering::SeqCst);
                        match api_version_body(&version) {
                            _ if version_upstream.api_down.load(Ordering::SeqCst) => {
                                StatusCode::INTERNAL_SERVER_ERROR.into_response()
                            }
                            Some(body) => body.into_response(),
                            None => StatusCode::NOT_FOUND.into_response(),
                        }
                    },
                ),
            )
            .route(
                "/dl/{name}/{version}/download",
                get(
                    |AxumPath((name, version)): AxumPath<(String, String)>| async move {
                        if name == "does_not_exist" || version.starts_with("99.") {
                            StatusCode::NOT_FOUND.into_response()
                        } else {
                            UPSTREAM_CRATE.into_response()
                        }
                    },
                ),
            );
        TestServer::start(app).await
    }

    fn license_filter(unknown: LicenseUnknown) -> CratesioFilter {
        CratesioFilter {
            license_enabled: true,
            license_allowed: vec!["MIT".to_string()],
            license_unknown: unknown,
            ..CratesioFilter::default()
        }
    }

    struct TestKellnr {
        data_dir: tempfile::TempDir,
        client: Router,
        storage: Arc<CratesIoCrateStorage>,
        db: Arc<dyn DbProvider>,
        metrics: Arc<Metrics>,
        upstream: Arc<Upstream>,
        _upstream_server: TestServer,
    }

    impl TestKellnr {
        async fn new() -> Self {
            Self::with_filter(CratesioFilter::default()).await
        }

        async fn with_filter(filter: CratesioFilter) -> Self {
            let upstream = Arc::new(Upstream::default());
            let data_dir = tempfile::tempdir().unwrap();
            let upstream_server = fake_cratesio(upstream.clone()).await;
            let settings = Settings {
                proxy: upstream_server.cratesio_proxy(),
                cratesio_filter: filter,
                ..kellnr_settings::test_settings_in(data_dir.path())
            };
            let storage =
                Box::new(FSStorage::new(&settings.crates_io_path()).unwrap()) as DynStorage;
            let storage = Arc::new(CratesIoCrateStorage::new(&settings, storage));
            let db: Arc<dyn DbProvider> =
                Arc::new(kellnr_test_db::sqlite_database(&settings).await);

            let metrics = Arc::new(Metrics::new("test"));
            TestKellnr {
                data_dir,
                client: app(settings, storage.clone(), db.clone(), metrics.clone()),
                storage,
                db,
                metrics,
                upstream,
                _upstream_server: upstream_server,
            }
        }

        async fn download(&self, name: &str, version: &str) -> (StatusCode, Bytes) {
            let r = self
                .client
                .clone()
                .oneshot(
                    Request::get(format!("/api/v1/cratesio/{name}/{version}/download"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = r.status();
            (status, r.into_body().collect().await.unwrap().to_bytes())
        }

        async fn is_cached(&self, name: &str, version: &str) -> bool {
            self.storage
                .exists(
                    &OriginalName::try_from(name).unwrap(),
                    &Version::try_from(version).unwrap(),
                )
                .await
                .unwrap()
        }

        async fn cache(&self, name: &str, version: &str) {
            self.storage
                .put(
                    &OriginalName::try_from(name).unwrap(),
                    &Version::try_from(version).unwrap(),
                    Bytes::from_static(UPSTREAM_CRATE),
                )
                .await
                .unwrap();
        }

        fn proxy_cache_lines(&self) -> Vec<String> {
            proxy_cache_lines(&self.metrics)
        }

        fn api_calls(&self) -> usize {
            self.upstream.api_calls.load(Ordering::SeqCst)
        }
    }

    fn app(
        settings: Settings,
        storage: Arc<CratesIoCrateStorage>,
        db: Arc<dyn DbProvider>,
        metrics: Arc<Metrics>,
    ) -> Router {
        let download_filters = Arc::new(DownloadFilters::from_settings(&settings).unwrap());
        let proxy_client = kellnr_cratesio_sync::cratesio_downloader::CLIENT.clone();
        let state = AppStateData {
            // Short waits between tries, so tests of a failing upstream stay fast.
            cratesio_sync: CratesioSync::with_retry_base_delay(
                SyncConfig {
                    db: db.clone(),
                    client: proxy_client.clone(),
                    proxy: &settings.proxy,
                    storage: storage.clone(),
                    filters: download_filters.cratesio.clone(),
                },
                std::time::Duration::from_millis(10),
            ),
            download_filters,
            index_filters: Arc::default(),
            proxy_client,
            settings: settings.into(),
            cratesio_storage: storage,
            db,
            metrics,
            ..kellnr_http::test_support::test_state()
        };

        let routes = Router::new()
            .route("/", get(search))
            .route("/{package}/{version}/download", get(download))
            .route_layer(middleware::from_fn_with_state(
                state.clone(),
                cratesio_enabled,
            ));

        Router::new()
            .nest("/api/v1/cratesio", routes)
            .with_state(state)
    }

    fn proxy_cache_lines(metrics: &Metrics) -> Vec<String> {
        metrics
            .render(&ScrapeValues::default())
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("kellnr_proxy_cache_requests_total"))
            .map(str::to_string)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// A Kellnr on `db` with "upstream" 1.0.0 in the cache.
    async fn kellnr_with_cached_crate(
        db: Arc<dyn DbProvider>,
        filter: CratesioFilter,
    ) -> (Router, tempfile::TempDir, Arc<Metrics>) {
        let data_dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            proxy: kellnr_settings::Proxy {
                enabled: true,
                ..kellnr_settings::Proxy::default()
            },
            cratesio_filter: filter,
            ..kellnr_settings::test_settings_in(data_dir.path())
        };
        let storage = Box::new(FSStorage::new(&settings.crates_io_path()).unwrap()) as DynStorage;
        let storage = Arc::new(CratesIoCrateStorage::new(&settings, storage));
        storage
            .put(
                &OriginalName::try_from("upstream").unwrap(),
                &Version::try_from("1.0.0").unwrap(),
                Bytes::from_static(UPSTREAM_CRATE),
            )
            .await
            .unwrap();
        let metrics = Arc::new(Metrics::new("test"));
        let client = app(settings, storage, db, metrics.clone());
        (client, data_dir, metrics)
    }

    async fn status_of(client: &Router, uri: &str) -> StatusCode {
        client
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn cache_hit_without_filters_needs_no_database() {
        // The mock panics on any database call
        let db = Arc::new(kellnr_db::mock::MockDb::new());
        let (client, _data_dir, metrics) =
            kellnr_with_cached_crate(db, CratesioFilter::default()).await;

        let status = status_of(&client, "/api/v1/cratesio/upstream/1.0.0/download").await;

        assert_eq!(StatusCode::OK, status);
        assert_eq!(
            vec![
                "kellnr_proxy_cache_requests_total{result=\"hit\"} 1",
                "kellnr_proxy_cache_requests_total{result=\"miss\"} 0"
            ],
            proxy_cache_lines(&metrics)
        );
    }

    #[tokio::test]
    async fn known_license_is_not_queried_again() {
        let db = TestDb::sqlite().await;
        let index: IndexMetadata = serde_json::from_str(&index_line("1.0.0", true)).unwrap();
        let licenses = [("1.0.0".to_string(), "MIT".to_string())].into();
        db.add_cratesio_prefetch_data(
            &OriginalName::try_from("upstream").unwrap(),
            "etag",
            "",
            None,
            &[index],
            &licenses,
        )
        .await
        .unwrap();
        let (client, _data_dir, _metrics) =
            kellnr_with_cached_crate(db.provider(), license_filter(LicenseUnknown::Deny)).await;
        let download = || status_of(&client, "/api/v1/cratesio/upstream/1.0.0/download");

        assert_eq!(StatusCode::OK, download().await);
        // Later downloads would fail if they looked up the license again.
        test_drop_table(&db, "cratesio_meta").await.unwrap();
        for _ in 0..2 {
            assert_eq!(StatusCode::OK, download().await);
        }
    }

    #[tokio::test]
    async fn download_not_existing_package() {
        let kellnr = TestKellnr::new().await;

        let (status, _) = kellnr.download("does_not_exist", "0.1.0").await;

        assert_eq!(StatusCode::NOT_FOUND, status);
    }

    #[tokio::test]
    async fn download_invalid_package_name() {
        let kellnr = TestKellnr::new().await;

        let (status, _) = kellnr.download("-invalid_name", "0.1.0").await;

        // An invalid crate name is rejected by the `OriginalName` extractor
        // before reaching the handler.
        assert_eq!(StatusCode::BAD_REQUEST, status);
    }

    #[tokio::test]
    async fn download_not_existing_version() {
        let kellnr = TestKellnr::new().await;

        let (status, _) = kellnr.download("upstream", "99.1.0").await;

        assert_eq!(StatusCode::NOT_FOUND, status);
    }

    #[tokio::test]
    async fn download_invalid_package_version() {
        let kellnr = TestKellnr::new().await;

        let (status, _) = kellnr.download("upstream", "0.a.0").await;

        // Invalid semver is rejected during path deserialization (400 Bad Request)
        assert_eq!(StatusCode::BAD_REQUEST, status);
    }

    #[tokio::test]
    async fn cratesio_disabled_returns_404() {
        let settings = kellnr_settings::test_settings();
        let storage = Box::new(MemoryStorage::new()) as DynStorage;
        let storage = Arc::new(CratesIoCrateStorage::new(&settings, storage));
        let client = app(
            settings,
            storage,
            Arc::new(kellnr_db::mock::MockDb::new()),
            Arc::new(Metrics::new("test")),
        );

        let r = client
            .oneshot(
                Request::get("/api/v1/cratesio/upstream/1.0.0/download")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(StatusCode::NOT_FOUND, r.status());
    }

    #[tokio::test]
    async fn cold_download_is_verified_and_cached_on_first_fetch() {
        // Regression test: the index was never fetched through Kellnr, so the
        // checksum is unknown until the download syncs the crate.
        let kellnr = TestKellnr::new().await;

        let (status, body) = kellnr.download("upstream", "1.0.0").await;

        assert_eq!(StatusCode::OK, status);
        assert_eq!(UPSTREAM_CRATE, &body[..]);
        assert!(kellnr.is_cached("upstream", "1.0.0").await);
        assert_eq!(
            vec![
                "kellnr_proxy_cache_requests_total{result=\"hit\"} 0",
                "kellnr_proxy_cache_requests_total{result=\"miss\"} 1"
            ],
            kellnr.proxy_cache_lines()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn download_returns_500_if_the_cached_crate_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;

        let kellnr = TestKellnr::new().await;
        kellnr.cache("upstream", "1.0.0").await;
        let file = kellnr.data_dir.path().join("cratesio/upstream-1.0.0.crate");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&file).is_ok() {
            // Running as root, the file stays readable.
            return;
        }

        let (status, _) = kellnr.download("upstream", "1.0.0").await;

        assert_eq!(StatusCode::INTERNAL_SERVER_ERROR, status);
    }

    #[tokio::test]
    async fn download_after_sync_does_not_sync_again() {
        let kellnr = TestKellnr::new().await;

        kellnr.download("upstream", "1.0.0").await;
        kellnr.download("upstream", "1.1.0").await;

        assert_eq!(1, kellnr.api_calls());
    }

    #[tokio::test]
    async fn concurrent_cold_downloads_sync_once() {
        let kellnr = TestKellnr::new().await;

        let (a, b) = tokio::join!(
            kellnr.download("upstream", "1.0.0"),
            kellnr.download("upstream", "1.1.0"),
        );

        assert_eq!(StatusCode::OK, a.0);
        assert_eq!(StatusCode::OK, b.0);
        assert_eq!(1, kellnr.api_calls());
        assert_eq!(1, kellnr.upstream.index_calls.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn download_rejects_crate_with_wrong_checksum() {
        let kellnr = TestKellnr::new().await;

        let (status, _) = kellnr.download("upstream", "1.3.0").await;

        assert_eq!(StatusCode::BAD_GATEWAY, status);
        assert!(!kellnr.is_cached("upstream", "1.3.0").await);
    }

    #[tokio::test]
    async fn download_serves_but_does_not_cache_crate_without_known_checksum() {
        // The index of the crate cannot be synced
        let kellnr = TestKellnr::new().await;

        let (status, body) = kellnr.download("noindex", "1.0.0").await;

        assert_eq!(StatusCode::OK, status);
        assert_eq!(UPSTREAM_CRATE, &body[..]);
        assert!(!kellnr.is_cached("noindex", "1.0.0").await);
    }

    #[tokio::test]
    async fn license_filter_allows_allowed_license() {
        let kellnr = TestKellnr::with_filter(license_filter(LicenseUnknown::Deny)).await;

        let (status, _) = kellnr.download("upstream", "1.0.0").await;

        assert_eq!(StatusCode::OK, status);
    }

    #[tokio::test]
    async fn license_filter_denies_on_cache_miss() {
        let kellnr = TestKellnr::with_filter(license_filter(LicenseUnknown::Deny)).await;

        let (status, body) = kellnr.download("upstream", "1.1.0").await;

        assert_eq!(StatusCode::FORBIDDEN, status);
        assert_eq!(
            "Download of upstream@1.1.0 denied by Kellnr license filter: license \"GPL-3.0-only\" is not allowed",
            String::from_utf8_lossy(&body)
        );
        assert!(!kellnr.is_cached("upstream", "1.1.0").await);
    }

    #[tokio::test]
    async fn license_filter_denies_on_cache_hit() {
        let kellnr = TestKellnr::with_filter(license_filter(LicenseUnknown::Deny)).await;
        kellnr.cache("upstream", "1.1.0").await;

        let (status, _) = kellnr.download("upstream", "1.1.0").await;

        assert_eq!(StatusCode::FORBIDDEN, status);
        assert_eq!(
            vec![
                "kellnr_proxy_cache_requests_total{result=\"hit\"} 0",
                "kellnr_proxy_cache_requests_total{result=\"miss\"} 0"
            ],
            kellnr.proxy_cache_lines()
        );
    }

    #[tokio::test]
    async fn license_filter_decides_on_declared_no_license() {
        let deny = TestKellnr::with_filter(license_filter(LicenseUnknown::Deny)).await;
        let allow = TestKellnr::with_filter(license_filter(LicenseUnknown::Allow)).await;

        assert_eq!(
            StatusCode::FORBIDDEN,
            deny.download("upstream", "1.2.0").await.0
        );
        assert_eq!(StatusCode::OK, allow.download("upstream", "1.2.0").await.0);
    }

    #[tokio::test]
    async fn license_unknown_decides_if_api_is_down_and_next_download_retries() {
        let deny = TestKellnr::with_filter(license_filter(LicenseUnknown::Deny)).await;
        deny.upstream.api_down.store(true, Ordering::SeqCst);
        let allow = TestKellnr::with_filter(license_filter(LicenseUnknown::Allow)).await;
        allow.upstream.api_down.store(true, Ordering::SeqCst);

        assert_eq!(
            StatusCode::FORBIDDEN,
            deny.download("upstream", "1.0.0").await.0
        );
        assert_eq!(StatusCode::OK, allow.download("upstream", "1.0.0").await.0);
        // The checksum was stored nonetheless
        assert!(allow.is_cached("upstream", "1.0.0").await);

        // The license is still unknown, so the next download fetches it once
        // the API is back, without syncing the index again
        deny.upstream.api_down.store(false, Ordering::SeqCst);
        assert_eq!(StatusCode::OK, deny.download("upstream", "1.0.0").await.0);
        // Three tries while the API was down, one after it is back
        assert_eq!(4, deny.api_calls());
        assert_eq!(1, deny.upstream.index_calls.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn exempt_crate_is_downloaded_regardless_of_license() {
        let mut filter = license_filter(LicenseUnknown::Deny);
        filter.license_exempt_crates = vec!["upstream".to_string()];
        let kellnr = TestKellnr::with_filter(filter).await;

        let (status, _) = kellnr.download("upstream", "1.1.0").await;

        assert_eq!(StatusCode::OK, status);
    }

    mod min_release_age {
        use chrono::{DateTime, TimeDelta, Utc};

        use super::*;

        const THREE_DAYS: u64 = 3 * 86_400;

        fn release_age(min_release_age_seconds: u64) -> CratesioFilter {
            CratesioFilter {
                min_release_age_seconds,
                ..CratesioFilter::default()
            }
        }

        fn ago(age: TimeDelta) -> DateTime<Utc> {
            Utc::now() - age
        }

        /// Stores the index entry of "upstream" 1.0.0, published at
        /// `pubtime`, with its license.
        async fn add_upstream(db: &dyn DbProvider, pubtime: Option<DateTime<Utc>>) {
            let index = IndexMetadata {
                pubtime,
                ..serde_json::from_str(&index_line("1.0.0", true)).unwrap()
            };
            let licenses = [("1.0.0".to_string(), "MIT".to_string())].into();
            db.add_cratesio_prefetch_data(
                &OriginalName::try_from("upstream").unwrap(),
                "etag",
                "",
                None,
                &[index],
                &licenses,
            )
            .await
            .unwrap();
        }

        /// A Kellnr with `filter` and "upstream" 1.0.0, published at
        /// `pubtime`, in the database and the cache.
        async fn kellnr(
            filter: CratesioFilter,
            pubtime: Option<DateTime<Utc>>,
        ) -> (Router, TestDb, tempfile::TempDir) {
            let db = TestDb::sqlite().await;
            add_upstream(&*db, pubtime).await;
            let (client, data_dir, _metrics) =
                kellnr_with_cached_crate(db.provider(), filter).await;
            (client, db, data_dir)
        }

        async fn download(client: &Router) -> StatusCode {
            status_of(client, "/api/v1/cratesio/upstream/1.0.0/download").await
        }

        fn assert_held_back((status, body): (StatusCode, Bytes)) {
            let message = String::from_utf8_lossy(&body);
            assert_eq!(StatusCode::FORBIDDEN, status, "{message}");
            assert!(
                message.starts_with(
                    "Download of upstream@1.0.0 denied by Kellnr release age filter: it was published on crates.io at "
                ),
                "{message}"
            );
            assert!(
                message
                    .contains("held back by the minimum release age of 3d for another 2d 22h 59m"),
                "{message}"
            );
        }

        #[tokio::test]
        async fn young_version_is_denied_also_from_the_cache() {
            let kellnr = TestKellnr::with_filter(release_age(THREE_DAYS)).await;
            add_upstream(kellnr.db.as_ref(), Some(ago(TimeDelta::hours(1)))).await;

            assert_held_back(kellnr.download("upstream", "1.0.0").await);
            assert!(!kellnr.is_cached("upstream", "1.0.0").await);

            // E.g. cached before the minimum release age was set
            kellnr.cache("upstream", "1.0.0").await;
            assert_held_back(kellnr.download("upstream", "1.0.0").await);
        }

        #[tokio::test]
        async fn old_enough_version_is_served() {
            let (client, _db, _data_dir) =
                kellnr(release_age(THREE_DAYS), Some(ago(TimeDelta::days(4)))).await;

            assert_eq!(StatusCode::OK, download(&client).await);
        }

        #[tokio::test]
        async fn version_without_publish_time_is_served() {
            let (client, _db, _data_dir) = kellnr(release_age(THREE_DAYS), None).await;

            assert_eq!(StatusCode::OK, download(&client).await);
        }

        #[tokio::test]
        async fn young_version_of_exempt_crate_is_served() {
            let exempt = CratesioFilter {
                min_release_age_exempt_crates: vec!["Upstream".to_string()],
                ..release_age(THREE_DAYS)
            };
            let (client, _db, _data_dir) = kellnr(exempt, Some(ago(TimeDelta::hours(1)))).await;

            assert_eq!(StatusCode::OK, download(&client).await);
        }

        #[tokio::test]
        async fn young_version_is_served_without_min_release_age() {
            let (client, _db, _data_dir) =
                kellnr(release_age(0), Some(ago(TimeDelta::hours(1)))).await;

            assert_eq!(StatusCode::OK, download(&client).await);
        }

        #[tokio::test]
        async fn version_missing_from_the_index_is_not_found() {
            let kellnr = TestKellnr::with_filter(release_age(THREE_DAYS)).await;

            let (status, _) = kellnr.download("noindex", "1.0.0").await;

            // Its age cannot be checked
            assert_eq!(StatusCode::NOT_FOUND, status);
            assert!(!kellnr.is_cached("noindex", "1.0.0").await);
        }

        #[tokio::test]
        async fn license_filter_alone_serves_a_version_missing_from_the_index() {
            let kellnr = TestKellnr::with_filter(license_filter(LicenseUnknown::Allow)).await;

            let (status, body) = kellnr.download("noindex", "1.0.0").await;

            // Served uncached, like without filters
            assert_eq!(StatusCode::OK, status);
            assert_eq!(UPSTREAM_CRATE, &body[..]);
            assert!(!kellnr.is_cached("noindex", "1.0.0").await);
        }

        #[tokio::test]
        async fn missing_license_causes_no_sync_without_license_filter() {
            let kellnr = TestKellnr::with_filter(release_age(THREE_DAYS)).await;
            let index = IndexMetadata {
                pubtime: Some(ago(TimeDelta::days(4))),
                ..serde_json::from_str(&index_line("1.0.0", true)).unwrap()
            };
            // Without a license
            kellnr
                .db
                .add_cratesio_prefetch_data(
                    &OriginalName::try_from("upstream").unwrap(),
                    "etag",
                    "",
                    None,
                    &[index],
                    &std::collections::HashMap::new(),
                )
                .await
                .unwrap();
            kellnr.cache("upstream", "1.0.0").await;

            let (status, _) = kellnr.download("upstream", "1.0.0").await;

            assert_eq!(StatusCode::OK, status);
            assert_eq!(0, kellnr.api_calls());
            assert_eq!(0, kellnr.upstream.index_calls.load(Ordering::SeqCst));
        }

        #[tokio::test]
        async fn known_publish_time_is_not_queried_again() {
            let (client, db, _data_dir) =
                kellnr(release_age(THREE_DAYS), Some(ago(TimeDelta::days(4)))).await;

            assert_eq!(StatusCode::OK, download(&client).await);
            // Later downloads would fail if they looked up the publish time again.
            test_drop_table(&db, "cratesio_index").await.unwrap();
            for _ in 0..2 {
                assert_eq!(StatusCode::OK, download(&client).await);
            }
        }
    }
}
