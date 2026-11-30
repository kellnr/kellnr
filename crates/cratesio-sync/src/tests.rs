use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::{Path as AxumPath, Query};
use axum::http::{HeaderMap, StatusCode as HttpStatus, header};
use axum::response::IntoResponse;
use axum::routing::get;
use kellnr_common::version::Version;
use kellnr_db::CrateVisibility;
use kellnr_db::mock::MockDb;
use kellnr_filter::FilterChain;
use kellnr_settings::CratesioFilter;
use kellnr_storage::object_storage::MemoryStorage;
use kellnr_test_db::TestDb;
use reqwest::Url;

use super::*;

const INDEX: &str = concat!(
    r#"{"name":"upstream","vers":"1.0.0","deps":[],"cksum":"aaa","features":{},"yanked":false}"#,
    "\n",
    r#"{"name":"upstream","vers":"1.1.0","deps":[],"cksum":"bbb","features":{},"yanked":false}"#,
);

/// The crate without its versions, as crates.io answers `?include=`.
const API_CRATE: &str = r#"{"crate": {"description": "An upstream crate"}}"#;

/// The versions of "upstream" on the fake crates.io API with their license.
const API_VERSIONS: &[(&str, Option<&str>)] = &[("1.0.0", Some("MIT")), ("1.1.0", None)];

fn api_version(num: &str) -> Option<serde_json::Value> {
    API_VERSIONS
        .iter()
        .find(|(vers, _)| *vers == num)
        .map(|(vers, license)| serde_json::json!({"num": vers, "license": license}))
}

/// A sync that waits only briefly between tries, so failing upstreams do not
/// slow the tests down.
fn test_sync(
    db: Arc<dyn DbProvider>,
    client: Client,
    proxy: &kellnr_settings::Proxy,
) -> CratesioSync {
    test_sync_with_storage(db, client, proxy, memory_storage())
}

fn test_sync_with_storage(
    db: Arc<dyn DbProvider>,
    client: Client,
    proxy: &kellnr_settings::Proxy,
    storage: Arc<CratesIoCrateStorage>,
) -> CratesioSync {
    let config = SyncConfig {
        db,
        client,
        proxy,
        storage,
        filters: FilterChain::default(),
    };
    CratesioSync::with_retry_base_delay(config, TEST_RETRY_BASE_DELAY)
}

const TEST_RETRY_BASE_DELAY: Duration = Duration::from_millis(10);

/// Like [`test_sync`], for a Kellnr whose crates.io license filter needs the
/// licenses.
fn test_sync_with_license_filter(
    db: Arc<dyn DbProvider>,
    client: Client,
    proxy: &kellnr_settings::Proxy,
) -> CratesioSync {
    let filters = FilterChain::cratesio(&CratesioFilter {
        license_enabled: true,
        license_allowed: vec!["MIT".to_string()],
        ..CratesioFilter::default()
    })
    .unwrap();
    let config = SyncConfig {
        db,
        client,
        proxy,
        storage: memory_storage(),
        filters,
    };
    CratesioSync::with_retry_base_delay(config, TEST_RETRY_BASE_DELAY)
}

fn memory_storage() -> Arc<CratesIoCrateStorage> {
    Arc::new(CratesIoCrateStorage::new(
        &kellnr_settings::Settings::default(),
        Box::new(MemoryStorage::new()),
    ))
}

#[derive(Default)]
struct Calls {
    index: AtomicUsize,
    api: AtomicUsize,
    /// The versions whose license was requested, in order.
    licenses: Mutex<Vec<String>>,
}

impl Calls {
    fn licenses(&self) -> Vec<String> {
        self.licenses.lock().unwrap().clone()
    }
}

/// The API routes of a fake crates.io. The crate is only served without its
/// versions, like crates.io answers `?include=`, so a sync that asks for all
/// versions fails. `api_ok` false makes every API request fail.
fn fake_api(api_ok: bool, calls: Arc<Calls>) -> Router {
    let list_versions_calls = calls.clone();
    let single_version_calls = calls.clone();
    Router::new()
        .route(
            "/api/{name}",
            get(move |Query(query): Query<HashMap<String, String>>| {
                let calls = calls.clone();
                async move {
                    calls.api.fetch_add(1, Ordering::SeqCst);
                    match (api_ok, query.get("include").map(String::as_str)) {
                        (false, _) => HttpStatus::INTERNAL_SERVER_ERROR.into_response(),
                        (true, Some("")) => API_CRATE.into_response(),
                        (true, _) => HttpStatus::BAD_REQUEST.into_response(),
                    }
                }
            }),
        )
        .route(
            "/api/{name}/versions",
            get(move |Query(query): Query<Vec<(String, String)>>| {
                let calls = list_versions_calls.clone();
                async move {
                    calls.api.fetch_add(1, Ordering::SeqCst);
                    if !api_ok {
                        return HttpStatus::INTERNAL_SERVER_ERROR.into_response();
                    }
                    let nums: Vec<String> = query
                        .into_iter()
                        .filter(|(key, _)| key == "nums[]")
                        .map(|(_, num)| num)
                        .collect();
                    calls.licenses.lock().unwrap().extend(nums.iter().cloned());
                    let versions: Vec<_> = nums.iter().filter_map(|n| api_version(n)).collect();
                    serde_json::json!({"versions": versions})
                        .to_string()
                        .into_response()
                }
            }),
        )
        .route(
            "/api/{name}/{version}",
            get(move |AxumPath((_, version)): AxumPath<(String, String)>| {
                let calls = single_version_calls.clone();
                async move {
                    calls.api.fetch_add(1, Ordering::SeqCst);
                    calls.licenses.lock().unwrap().push(version.clone());
                    match api_version(&version) {
                        Some(v) if api_ok => serde_json::json!({"version": v})
                            .to_string()
                            .into_response(),
                        Some(_) => HttpStatus::INTERNAL_SERVER_ERROR.into_response(),
                        None => HttpStatus::NOT_FOUND.into_response(),
                    }
                }
            }),
        )
}

/// A fake crates.io with a sparse index and the API of [`fake_api`]. The
/// index answers slowly, so concurrent syncs overlap.
async fn fake_cratesio(api_ok: bool, calls: Arc<Calls>) -> kellnr_settings::Proxy {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let index_calls = calls.clone();
    let app = Router::new()
        .route(
            "/index/{a}/{b}/{name}",
            get(move |headers: HeaderMap| {
                let calls = index_calls.clone();
                async move {
                    calls.index.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    if headers
                        .get(header::IF_NONE_MATCH)
                        .is_some_and(|etag| etag == "etag")
                    {
                        return HttpStatus::NOT_MODIFIED.into_response();
                    }
                    ([(header::ETAG, "etag")], INDEX).into_response()
                }
            }),
        )
        .merge(fake_api(api_ok, calls));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    kellnr_settings::Proxy {
        index: Url::parse(&format!("http://{addr}/index/")).unwrap(),
        api: Url::parse(&format!("http://{addr}/api/")).unwrap(),
        ..kellnr_settings::Proxy::default()
    }
}

/// What the database holds of "upstream": its description and the license
/// of each version, `None` if the crate is not stored.
async fn stored(db: &TestDb) -> Option<(Option<String>, HashMap<String, Option<String>>)> {
    let krate = db
        .search_in_crate_name_and_description(
            "upstream",
            10,
            0,
            true,
            &CrateVisibility::Unrestricted,
        )
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.is_cache)?;
    let mut licenses = HashMap::new();
    for vers in ["1.0.0", "1.1.0"] {
        let meta = db
            .get_cratesio_version_meta(
                &upstream().to_canonical(),
                &Version::try_from(vers).unwrap(),
            )
            .await
            .unwrap();
        if let Some(meta) = meta {
            licenses.insert(vers.to_string(), meta.license);
        }
    }
    Some((krate.description, licenses))
}

/// Stores the index of "upstream" with the entity tag `etag` and the
/// description "stored".
async fn store_upstream(db: &TestDb, etag: &str) {
    store_upstream_with_licenses(db, etag, &HashMap::new()).await;
}

async fn store_upstream_with_licenses(db: &TestDb, etag: &str, licenses: &HashMap<String, String>) {
    let indices: Vec<IndexMetadata> = INDEX
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    db.add_cratesio_prefetch_data(
        &upstream(),
        etag,
        "",
        Some("stored".to_string()),
        &indices,
        licenses,
    )
    .await
    .unwrap();
}

fn upstream() -> OriginalName {
    OriginalName::try_from("upstream").unwrap()
}

#[tokio::test]
async fn fetch_stores_index_and_licenses() {
    let calls = Arc::new(Calls::default());
    let proxy = fake_cratesio(true, calls.clone()).await;
    let db = TestDb::sqlite().await;
    let sync = test_sync_with_license_filter(db.provider(), Client::new(), &proxy);

    let synced = sync.sync(&upstream(), SyncSource::Fetch).await;

    assert_eq!(2, synced.written().unwrap().len());
    let (description, licenses) = stored(&db).await.unwrap();
    assert_eq!(Some("An upstream crate".to_string()), description);
    assert_eq!(2, licenses.len());
    assert_eq!(Some(&Some("MIT".to_string())), licenses.get("1.0.0"));
    assert_eq!(
        Some(&Some(UNKNOWN_LICENSE.to_string())),
        licenses.get("1.1.0")
    );
}

#[tokio::test]
async fn sync_requests_only_licenses_that_are_not_stored() {
    let calls = Arc::new(Calls::default());
    let proxy = fake_cratesio(true, calls.clone()).await;
    let db = TestDb::sqlite().await;
    let stored_licenses = [("1.0.0".to_string(), "Apache-2.0".to_string())].into();
    store_upstream_with_licenses(&db, "old-etag", &stored_licenses).await;
    let sync = test_sync_with_license_filter(db.provider(), Client::new(), &proxy);

    let synced = sync
        .sync(
            &upstream(),
            SyncSource::Refresh {
                etag: Some("old-etag".to_string()),
                last_modified: None,
            },
        )
        .await;

    assert!(matches!(synced, SyncOutcome::Written(_)));
    assert_eq!(vec!["1.1.0"], calls.licenses());
    let (_, licenses) = stored(&db).await.unwrap();
    assert_eq!(Some(&Some("Apache-2.0".to_string())), licenses.get("1.0.0"));
    assert_eq!(
        Some(&Some(UNKNOWN_LICENSE.to_string())),
        licenses.get("1.1.0")
    );
}

#[tokio::test]
async fn licenses_are_requested_in_chunks() {
    let calls = Arc::new(Calls::default());
    let proxy = fake_cratesio(true, calls.clone()).await;
    let db = TestDb::sqlite().await;
    let mut sync = test_sync_with_license_filter(db.provider(), Client::new(), &proxy);
    Arc::get_mut(&mut sync.inner).unwrap().licenses_per_request = 1;

    sync.sync(&upstream(), SyncSource::Fetch).await;

    // The description and one request per version
    assert_eq!(3, calls.api.load(Ordering::SeqCst));
    assert_eq!(vec!["1.0.0", "1.1.0"], calls.licenses());
    let (_, licenses) = stored(&db).await.unwrap();
    assert!(licenses.values().all(Option::is_some));
}

#[tokio::test]
async fn sync_without_license_filter_requests_no_licenses() {
    let calls = Arc::new(Calls::default());
    let proxy = fake_cratesio(true, calls.clone()).await;
    let db = TestDb::sqlite().await;
    let sync = test_sync(db.provider(), Client::new(), &proxy);

    let synced = sync.sync(&upstream(), SyncSource::Fetch).await;

    assert!(matches!(synced, SyncOutcome::Written(_)));
    assert!(calls.licenses().is_empty());
    assert_eq!(1, calls.api.load(Ordering::SeqCst));
    let (description, licenses) = stored(&db).await.unwrap();
    assert_eq!(Some("An upstream crate".to_string()), description);
    assert!(licenses.values().all(Option::is_none));
}

#[tokio::test]
async fn api_failure_still_stores_index() {
    let calls = Arc::new(Calls::default());
    let proxy = fake_cratesio(false, calls.clone()).await;
    let db = TestDb::sqlite().await;
    let sync = test_sync_with_license_filter(db.provider(), Client::new(), &proxy);

    let synced = sync.sync(&upstream(), SyncSource::Fetch).await;

    assert!(matches!(synced, SyncOutcome::Written(_)));
    let (description, licenses) = stored(&db).await.unwrap();
    assert_eq!(None, description);
    assert_eq!(2, licenses.len());
    assert!(licenses.values().all(Option::is_none));
    // The licenses are not requested from an API that just failed
    assert_eq!(MAX_TRIES as usize, calls.api.load(Ordering::SeqCst));
}

#[tokio::test]
async fn license_of_a_version_is_fetched_and_stored_without_the_index() {
    let calls = Arc::new(Calls::default());
    let proxy = fake_cratesio(true, calls.clone()).await;
    let db = TestDb::sqlite().await;
    store_upstream(&db, "etag").await;
    let sync = test_sync(db.provider(), Client::new(), &proxy);
    let version = |v| Version::try_from(v).unwrap();

    let mit = sync.fetch_license(&upstream(), &version("1.0.0")).await;
    let none = sync.fetch_license(&upstream(), &version("1.1.0")).await;
    let missing = sync.fetch_license(&upstream(), &version("9.9.9")).await;

    assert_eq!(Some("MIT".to_string()), mit);
    assert_eq!(Some(UNKNOWN_LICENSE.to_string()), none);
    assert_eq!(None, missing);
    assert_eq!(0, calls.index.load(Ordering::SeqCst));
    let (_, licenses) = stored(&db).await.unwrap();
    assert_eq!(Some(&Some("MIT".to_string())), licenses.get("1.0.0"));
    assert_eq!(
        Some(&Some(UNKNOWN_LICENSE.to_string())),
        licenses.get("1.1.0")
    );
}

#[tokio::test]
async fn concurrent_syncs_of_a_crate_share_one_job() {
    let calls = Arc::new(Calls::default());
    let proxy = fake_cratesio(true, calls.clone()).await;
    let db = TestDb::sqlite().await;
    let sync = test_sync(db.provider(), Client::new(), &proxy);

    // E.g. a download that misses the checksum while the prefetch worker
    // refreshes the same crate
    let name = upstream();
    let (a, b) = tokio::join!(
        sync.sync(&name, SyncSource::Fetch),
        sync.sync(
            &name,
            SyncSource::Refresh {
                etag: None,
                last_modified: None
            }
        ),
    );

    assert!(matches!(
        (a, b),
        (SyncOutcome::Written(_), SyncOutcome::Written(_))
    ));
    assert_eq!(1, calls.index.load(Ordering::SeqCst));
    assert_eq!(1, calls.api.load(Ordering::SeqCst));
    assert!(stored(&db).await.is_some());
    assert!(sync.inner.running.lock().unwrap().is_empty());
}

#[tokio::test]
async fn finished_sync_is_not_cached() {
    let calls = Arc::new(Calls::default());
    let proxy = fake_cratesio(true, calls.clone()).await;
    let db = TestDb::sqlite().await;
    let sync = test_sync(db.provider(), Client::new(), &proxy);

    sync.sync(&upstream(), SyncSource::Fetch).await;
    sync.sync(&upstream(), SyncSource::Fetch).await;

    assert_eq!(2, calls.index.load(Ordering::SeqCst));
    assert_eq!(2, calls.api.load(Ordering::SeqCst));
}

#[tokio::test]
async fn index_source_skips_stored_index() {
    let calls = Arc::new(Calls::default());
    let proxy = fake_cratesio(true, calls.clone()).await;
    let db = TestDb::sqlite().await;
    store_upstream(&db, "etag").await;
    let sync = test_sync(db.provider(), Client::new(), &proxy);

    let synced = sync
        .sync(
            &upstream(),
            SyncSource::Index {
                etag: Some("etag".to_string()),
                last_modified: None,
                data: INDEX.to_string(),
            },
        )
        .await;

    assert!(matches!(synced, SyncOutcome::Unchanged));
    assert_eq!(0, calls.api.load(Ordering::SeqCst));
    let (description, _) = stored(&db).await.unwrap();
    assert_eq!(Some("stored".to_string()), description);
}

#[tokio::test]
async fn index_source_stores_new_index_without_fetching_it() {
    let calls = Arc::new(Calls::default());
    let proxy = fake_cratesio(true, calls.clone()).await;
    let db = TestDb::sqlite().await;
    let sync = test_sync(db.provider(), Client::new(), &proxy);

    let synced = sync
        .sync(
            &upstream(),
            SyncSource::Index {
                etag: Some("etag".to_string()),
                last_modified: None,
                data: INDEX.to_string(),
            },
        )
        .await;

    assert!(matches!(synced, SyncOutcome::Written(_)));
    assert_eq!(0, calls.index.load(Ordering::SeqCst));
    assert_eq!(1, calls.api.load(Ordering::SeqCst));
    assert!(stored(&db).await.is_some());
}

#[tokio::test]
async fn refresh_of_unchanged_index_writes_nothing() {
    let calls = Arc::new(Calls::default());
    let proxy = fake_cratesio(true, calls.clone()).await;
    let db = TestDb::sqlite().await;
    let sync = test_sync(db.provider(), Client::new(), &proxy);

    let synced = sync
        .sync(
            &upstream(),
            SyncSource::Refresh {
                etag: Some("etag".to_string()),
                last_modified: None,
            },
        )
        .await;

    assert!(matches!(synced, SyncOutcome::Unchanged));
    assert_eq!(1, calls.index.load(Ordering::SeqCst));
    assert_eq!(0, calls.api.load(Ordering::SeqCst));
    assert!(stored(&db).await.is_none());
}

#[tokio::test]
async fn refresh_of_changed_index_writes_it() {
    let calls = Arc::new(Calls::default());
    let proxy = fake_cratesio(true, calls.clone()).await;
    let db = TestDb::sqlite().await;
    let sync = test_sync(db.provider(), Client::new(), &proxy);

    let synced = sync
        .sync(
            &upstream(),
            SyncSource::Refresh {
                etag: Some("old-etag".to_string()),
                last_modified: None,
            },
        )
        .await;

    assert_eq!(2, synced.written().unwrap().len());
    assert_eq!(1, calls.api.load(Ordering::SeqCst));
    assert!(stored(&db).await.is_some());
}

#[tokio::test]
async fn crate_missing_upstream_is_not_found() {
    let calls = Arc::new(Calls::default());
    let proxy = fake_cratesio(true, calls.clone()).await;
    let db = TestDb::sqlite().await;
    let sync = test_sync(db.provider(), Client::new(), &proxy);

    // The fake index only serves crates with more than three characters.
    let synced = sync
        .sync(&OriginalName::try_from("ab").unwrap(), SyncSource::Fetch)
        .await;

    assert!(matches!(synced, SyncOutcome::NotFound));
    assert!(stored(&db).await.is_none());
}

#[tokio::test]
async fn invalid_index_url_fails() {
    let proxy = kellnr_settings::Proxy {
        index: Url::parse("ftp://index.example.com/").unwrap(),
        ..kellnr_settings::Proxy::default()
    };
    let sync = test_sync(Arc::new(MockDb::new()), Client::new(), &proxy);

    let synced = sync.sync(&upstream(), SyncSource::Fetch).await;

    assert!(matches!(synced, SyncOutcome::Failed));
}

#[tokio::test]
async fn panicking_sync_does_not_block_later_syncs() {
    let mut db = MockDb::new();
    db.expect_is_cratesio_cache_up_to_date()
        .returning(|_, _, _| panic!("database failure"));
    let sync = test_sync(
        Arc::new(db),
        Client::new(),
        &kellnr_settings::Proxy::default(),
    );

    let synced = sync
        .sync(
            &upstream(),
            SyncSource::Index {
                etag: None,
                last_modified: None,
                data: INDEX.to_string(),
            },
        )
        .await;

    // A later sync of the crate starts a new job instead of joining this one
    assert!(matches!(synced, SyncOutcome::Failed));
    assert!(sync.inner.running.lock().unwrap().is_empty());
}

#[test]
fn crate_sub_path_follows_sparse_index_layout() {
    let path = |n: &str| crate_sub_path(&OriginalName::try_from(n).unwrap());

    assert_eq!("1/a", path("a"));
    assert_eq!("2/ab", path("ab"));
    assert_eq!("3/a/abc", path("abc"));
    assert_eq!("ab/cd/abcd", path("abcd"));
    assert_eq!("fo/o-/foo-bar", path("Foo-Bar"));
    assert_eq!("fo/o_/foo_bar", path("foo_bar"));
}

/// A fake crates.io whose index answers 503 and whose API answers 429 to the
/// first request.
async fn flaky_cratesio(calls: Arc<Calls>) -> kellnr_settings::Proxy {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let index_calls = calls.clone();
    let app = Router::new()
        .route(
            "/index/{a}/{b}/{name}",
            get(move || {
                let calls = index_calls.clone();
                async move {
                    if calls.index.fetch_add(1, Ordering::SeqCst) == 0 {
                        HttpStatus::SERVICE_UNAVAILABLE.into_response()
                    } else {
                        INDEX.into_response()
                    }
                }
            }),
        )
        .route(
            "/api/{name}",
            get(move || {
                let calls = calls.clone();
                async move {
                    if calls.api.fetch_add(1, Ordering::SeqCst) == 0 {
                        (HttpStatus::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "0")])
                            .into_response()
                    } else {
                        API_CRATE.into_response()
                    }
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    kellnr_settings::Proxy {
        index: Url::parse(&format!("http://{addr}/index/")).unwrap(),
        api: Url::parse(&format!("http://{addr}/api/")).unwrap(),
        ..kellnr_settings::Proxy::default()
    }
}

#[tokio::test]
async fn server_errors_and_rate_limits_are_retried() {
    let calls = Arc::new(Calls::default());
    let proxy = flaky_cratesio(calls.clone()).await;
    let db = TestDb::sqlite().await;
    let sync = test_sync(db.provider(), Client::new(), &proxy);

    let synced = sync.sync(&upstream(), SyncSource::Fetch).await;

    assert_eq!(2, synced.written().unwrap().len());
    assert_eq!(2, calls.index.load(Ordering::SeqCst));
    assert_eq!(2, calls.api.load(Ordering::SeqCst));
    let (description, _) = stored(&db).await.unwrap();
    assert_eq!(Some("An upstream crate".to_string()), description);
}

#[tokio::test]
async fn retries_wait_with_backoff() {
    let tries = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/",
        get({
            let tries = tries.clone();
            move || async move {
                tries.fetch_add(1, Ordering::SeqCst);
                HttpStatus::BAD_GATEWAY
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = Client::new();
    let start = std::time::Instant::now();

    let response = send_with_retries("test", Duration::from_millis(50), || {
        client.get(format!("http://{addr}/"))
    })
    .await
    .unwrap();

    assert_eq!(StatusCode::BAD_GATEWAY, response.status());
    assert_eq!(MAX_TRIES as usize, tries.load(Ordering::SeqCst));
    // 50ms before the second and 100ms before the third try
    assert!(start.elapsed() >= Duration::from_millis(150));
}

mod remove_deleted {
    use bytes::Bytes;

    use super::*;

    /// A crates.io that deleted "upstream" 1.1.0, or the whole crate if
    /// `index` is `None`.
    async fn cratesio_after_deletion(index: Option<&'static str>) -> kellnr_settings::Proxy {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/index/{a}/{b}/{name}",
            get(move || async move {
                match index {
                    Some(index) => ([(header::ETAG, "new")], index).into_response(),
                    None => HttpStatus::NOT_FOUND.into_response(),
                }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        kellnr_settings::Proxy {
            index: Url::parse(&format!("http://{addr}/index/")).unwrap(),
            api: Url::parse(&format!("http://{addr}/api/")).unwrap(),
            ..kellnr_settings::Proxy::default()
        }
    }

    const INDEX_WITHOUT_1_1_0: &str = concat!(
        r#"{"name":"upstream","vers":"1.0.0","deps":[],"cksum":"aaa","features":{},"yanked":false}"#,
        "\n",
    );

    /// Syncs "upstream", cached with 1.0.0 and 1.1.0 and both crate files,
    /// against a crates.io that serves `index`. Returns which versions are
    /// still in the database and the storage.
    async fn sync_after_deletion(
        index: Option<&'static str>,
        remove_deleted_versions: bool,
    ) -> (SyncOutcome, Vec<&'static str>, Vec<&'static str>) {
        let proxy = kellnr_settings::Proxy {
            remove_deleted_versions,
            ..cratesio_after_deletion(index).await
        };
        let db = TestDb::sqlite().await;
        store_upstream(&db, "old").await;
        let storage = memory_storage();
        for vers in ["1.0.0", "1.1.0"] {
            storage
                .put(
                    &upstream(),
                    &Version::try_from(vers).unwrap(),
                    Bytes::from_static(b"crate"),
                )
                .await
                .unwrap();
        }
        let sync = test_sync_with_storage(db.provider(), Client::new(), &proxy, storage.clone());

        let outcome = sync
            .sync(
                &upstream(),
                SyncSource::Refresh {
                    etag: Some("old".to_string()),
                    last_modified: None,
                },
            )
            .await;

        let mut in_db = Vec::new();
        let mut in_storage = Vec::new();
        for vers in ["1.0.0", "1.1.0"] {
            let version = Version::try_from(vers).unwrap();
            let meta = db
                .get_cratesio_version_meta(&upstream().to_canonical(), &version)
                .await
                .unwrap();
            if meta.is_some() {
                in_db.push(vers);
            }
            if storage.exists(&upstream(), &version).await.unwrap() {
                in_storage.push(vers);
            }
        }
        (outcome, in_db, in_storage)
    }

    #[tokio::test]
    async fn deleted_version_is_removed_with_its_crate_file() {
        let (outcome, in_db, in_storage) =
            sync_after_deletion(Some(INDEX_WITHOUT_1_1_0), true).await;

        assert!(matches!(outcome, SyncOutcome::Written(_)));
        assert_eq!(vec!["1.0.0"], in_db);
        assert_eq!(vec!["1.0.0"], in_storage);
    }

    #[tokio::test]
    async fn deleted_crate_is_removed_with_its_crate_files() {
        let (outcome, in_db, in_storage) = sync_after_deletion(None, true).await;

        assert!(matches!(outcome, SyncOutcome::NotFound));
        assert!(in_db.is_empty());
        assert!(in_storage.is_empty());
    }

    #[tokio::test]
    async fn deleted_versions_are_kept_by_default() {
        for index in [Some(INDEX_WITHOUT_1_1_0), None] {
            let (_, in_db, in_storage) = sync_after_deletion(index, false).await;

            assert_eq!(vec!["1.0.0", "1.1.0"], in_db);
            assert_eq!(vec!["1.0.0", "1.1.0"], in_storage);
        }
    }
}
