use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, header};
use hyper::StatusCode;
use kellnr_common::background_tasks::BackgroundTasks;
use kellnr_common::base_url::BaseUrl;
use kellnr_common::cratesio_prefetch_msg::{CratesioPrefetchMsg, InsertData, UpdateData};
use kellnr_common::index_metadata::IndexMetadata;
use kellnr_common::original_name::OriginalName;
use kellnr_common::prefetch::{Prefetch, is_not_modified, quote_etag};
use kellnr_common::version::Version;
use kellnr_cratesio_sync::cratesio_downloader::{download_crate, has_checksum};
use kellnr_cratesio_sync::{CratesioSync, SyncSource, crate_sub_path};
use kellnr_db::DbProvider;
use kellnr_db::provider::PrefetchState;
use kellnr_filter::{CrateInfo, FilterChain, IndexFilterChain, Verdict};
use kellnr_http::error::ApiResult;
use kellnr_http::state::{CratesIoPrefetchSenderState, DbState, IndexFiltersState, SettingsState};
use kellnr_storage::cratesio_crate_storage::CratesIoCrateStorage;
use moka::future::Cache;
use reqwest::Client;
use tracing::{error, trace, warn};

use super::config_json::{ConfigJson, IndexKind};
use crate::prefetch_response::PrefetchResponse;

pub static UPDATE_INTERVAL_SECS: u64 = 60 * 120; // 2h background update interval
pub static UPDATE_CACHE_TIMEOUT_SECS: u64 = 60 * 30; // 30 min cache timeout
static UPDATE_LIST_RETRY_SECS: u64 = 60; // retry delay if an update round cannot run
static CLIENT: std::sync::OnceLock<Client> = std::sync::OnceLock::new();

fn get_client(settings: &kellnr_settings::Proxy) -> &'static Client {
    CLIENT.get_or_init(|| {
        kellnr_cratesio_sync::cratesio_downloader::build_client(
            &settings.user_agent,
            Duration::from_secs(settings.connect_timeout_seconds),
            Duration::from_secs(settings.request_timeout_seconds),
        )
    })
}

/// Get crates.io proxy configuration
///
/// Returns the sparse registry configuration for the crates.io proxy.
#[utoipa::path(
    get,
    path = "/config.json",
    tag = "cratesio",
    responses(
        (status = 200, description = "Crates.io proxy configuration", body = ConfigJson)
    ),
    security(("cargo_token" = []))
)]
#[allow(clippy::unused_async)] // part of the router
pub async fn config_cratesio(State(settings): SettingsState) -> Json<ConfigJson> {
    Json(ConfigJson::new(&settings, IndexKind::CratesIo))
}

/// Prefetch crate metadata from crates.io (3+ char names)
///
/// Fetches and caches crate index metadata from crates.io for crates with
/// names of 3 or more characters. Versions that an index filter leaves out
/// are not served.
#[utoipa::path(
    get,
    path = "/{a}/{b}/{name}",
    tag = "cratesio",
    params(
        ("a" = String, Path, description = "First two characters of crate name"),
        ("b" = String, Path, description = "Next two characters of crate name"),
        ("name" = String, Path, description = "Full crate name")
    ),
    responses(
        (status = 200, description = "Crate index metadata"),
        (status = 304, description = "Not modified"),
        (status = 404, description = "Crate not found"),
        (status = 502, description = "Crates.io is not reachable")
    ),
    security(("cargo_token" = []))
)]
pub async fn prefetch_cratesio(
    Path((_a, _b, name)): Path<(String, String, OriginalName)>,
    headers: HeaderMap,
    State(db): DbState,
    State(sender): CratesIoPrefetchSenderState,
    State(settings): SettingsState,
    State(index_filters): IndexFiltersState,
) -> ApiResult<PrefetchResponse> {
    serve_cratesio_index(
        name,
        headers,
        &db,
        &sender,
        &settings.proxy,
        &index_filters.cratesio,
    )
    .await
}

/// Prefetch crate metadata from crates.io (1-2 char names)
///
/// Fetches and caches crate index metadata from crates.io for crates with
/// names of 1-2 characters. Versions that an index filter leaves out are not
/// served.
#[utoipa::path(
    get,
    path = "/{a}/{name}",
    tag = "cratesio",
    params(
        ("a" = String, Path, description = "Length prefix (1 or 2)"),
        ("name" = String, Path, description = "Full crate name")
    ),
    responses(
        (status = 200, description = "Crate index metadata"),
        (status = 304, description = "Not modified"),
        (status = 404, description = "Crate not found"),
        (status = 502, description = "Crates.io is not reachable")
    ),
    security(("cargo_token" = []))
)]
pub async fn prefetch_len2_cratesio(
    Path((_a, name)): Path<(String, OriginalName)>,
    headers: HeaderMap,
    State(db): DbState,
    State(sender): CratesIoPrefetchSenderState,
    State(settings): SettingsState,
    State(index_filters): IndexFiltersState,
) -> ApiResult<PrefetchResponse> {
    serve_cratesio_index(
        name,
        headers,
        &db,
        &sender,
        &settings.proxy,
        &index_filters.cratesio,
    )
    .await
}

pub fn init_cratesio_prefetch_thread(
    sender: flume::Sender<CratesioPrefetchMsg>,
    num_threads: usize,
    args: CratesIoPrefetchArgs,
    tasks: &BackgroundTasks,
) {
    let args = Arc::new(args);
    // Workers that take messages to update the crates.io index, one message
    // per round.
    for _ in 0..num_threads {
        let args = args.clone();
        let shutdown = tasks.shutdown_token();
        tasks.spawn_loop("crates.io prefetch worker", move || {
            let (args, shutdown) = (args.clone(), shutdown.clone());
            async move {
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => {}
                    msg = args.recv.recv_async() => process_prefetch_msg(msg, &args).await,
                }
                Duration::ZERO
            }
        });
    }

    spawn_index_update(args.db.clone(), sender, tasks);
}

/// Periodically checks if the crates.io index needs to be updated and sends
/// update messages to the prefetch workers.
fn spawn_index_update(
    db: Arc<dyn DbProvider>,
    sender: flume::Sender<CratesioPrefetchMsg>,
    tasks: &BackgroundTasks,
) {
    tasks.spawn_loop("crates.io index update", move || {
        let (db, sender) = (db.clone(), sender.clone());
        async move { Duration::from_secs(queue_update_round(db.as_ref(), &sender).await) }
    });
}

/// Answers a sparse index request for the crates.io crate `name`, without the
/// versions that the index filters leave out.
async fn serve_cratesio_index(
    name: OriginalName,
    headers: HeaderMap,
    db: &Arc<dyn DbProvider>,
    sender: &flume::Sender<CratesioPrefetchMsg>,
    proxy_settings: &kellnr_settings::Proxy,
    filters: &IndexFilterChain,
) -> ApiResult<PrefetchResponse> {
    if filters.is_empty() {
        return PrefetchResponse::from_result(
            internal_prefetch_cratesio(name, headers, db, sender, proxy_settings).await,
        );
    }

    // A filter can decide differently over time, e.g. by the age of a
    // version, also if the cached entry does not change. So the cached entry
    // is always loaded, and only the ETag of the filtered entry answers with
    // a 304.
    let prefetch =
        internal_prefetch_cratesio(name.clone(), HeaderMap::new(), db, sender, proxy_settings)
            .await?;
    let Some(data) = filters.filter(&name, &prefetch.data) else {
        // Like a crate that does not exist on crates.io, so that cargo
        // reports that no matching package was found.
        return Err(StatusCode::NOT_FOUND.into());
    };
    let etag = quote_etag(&sha256::digest(&data));
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|h| h.to_str().ok());
    if is_not_modified(if_none_match, None, &etag, "") {
        return Ok(PrefetchResponse::NotModified);
    }
    Ok(PrefetchResponse::Filtered { data, etag })
}

async fn internal_prefetch_cratesio(
    name: OriginalName,
    headers: HeaderMap,
    db: &Arc<dyn DbProvider>,
    sender: &flume::Sender<CratesioPrefetchMsg>,
    proxy_settings: &kellnr_settings::Proxy,
) -> Result<Prefetch, StatusCode> {
    let if_modified_since = headers
        .get("if-modified-since")
        .map(|h| h.to_str().unwrap_or_default().to_string());
    let if_none_match = headers
        .get("if-none-match")
        .map(|h| h.to_str().unwrap_or_default().to_string());

    trace!(
        "Prefetching {name} from crates.io cache: Etag {if_none_match:?} - LM {if_modified_since:?}",
    );

    let prefetch_state = db
        .is_cratesio_cache_up_to_date(&name, if_none_match.clone(), if_modified_since.clone())
        .await
        .map_err(|e| {
            error!("Could not check if cache is up to date for {name}. Error {e}",);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    // The client's conditional headers are only used to answer locally. The
    // upstream refresh must use the validators stored in the database, else a
    // client could send the current upstream ETag, get a 304 from crates.io and
    // keep stale index data (e.g. missing yanks) cached.
    match prefetch_state {
        PrefetchState::NeedsUpdate(p) => {
            background_update(
                name.clone(),
                sender,
                p.etag.clone(),
                p.last_modified.clone(),
            );
            trace!("Prefetching {name} from crates.io cache: Needs Update");
            Ok(p)
        }
        PrefetchState::UpToDate {
            etag,
            last_modified,
        } => {
            background_update(name.clone(), sender, etag, last_modified);
            trace!("Prefetching {name} from crates.io cache: Up to Date");
            Err(StatusCode::NOT_MODIFIED)
        }
        PrefetchState::NotFound => {
            let index_url = proxy_settings.index_url().map_err(|e| {
                error!("Invalid proxy.index: {e}");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
            Ok(fetch_cratesio_prefetch(name, &index_url, sender, proxy_settings).await?)
        }
    }
}

fn background_update(
    name: OriginalName,
    sender: &flume::Sender<CratesioPrefetchMsg>,
    stored_etag: String,
    stored_last_modified: String,
) {
    if let Err(e) = sender.send(CratesioPrefetchMsg::Update(UpdateData {
        name,
        etag: Some(stored_etag),
        last_modified: Some(stored_last_modified),
    })) {
        error!("Could not send update message: {e}");
    }
}

/// Queues an update of all cached crates and returns the seconds until the
/// next round. While messages are still queued, the round is postponed, so
/// rounds do not pile up if the workers cannot keep up.
async fn queue_update_round(
    db: &dyn DbProvider,
    sender: &flume::Sender<CratesioPrefetchMsg>,
) -> u64 {
    if !sender.is_empty() {
        warn!(
            "Postponing the crates.io index update, {} updates are still queued",
            sender.len()
        );
        return UPDATE_LIST_RETRY_SECS;
    }

    match db.get_cratesio_index_update_list().await {
        Ok(crates) => {
            for c in crates {
                if let Err(e) = sender.send(c) {
                    error!("Could not send update message: {e}");
                }
            }
            UPDATE_INTERVAL_SECS
        }
        Err(e) => {
            error!("Could not get crates.io index update list: {e}");
            UPDATE_LIST_RETRY_SECS
        }
    }
}

#[derive(Clone)]
pub struct CratesIoPrefetchArgs {
    pub db: Arc<dyn DbProvider>,
    pub cache: Cache<OriginalName, String>,
    pub recv: flume::Receiver<CratesioPrefetchMsg>,
    pub download_on_update: bool,
    pub url: BaseUrl,
    pub storage: Arc<CratesIoCrateStorage>,
    pub proxy_settings: Arc<kellnr_settings::Proxy>,
    pub sync: CratesioSync,
    pub filters: FilterChain,
}

async fn process_prefetch_msg(
    msg: Result<CratesioPrefetchMsg, flume::RecvError>,
    args: &CratesIoPrefetchArgs,
) {
    let synced = handle_cratesio_prefetch_msg(msg, args).await;

    // If the download_on_update flag is set, do not only update the prefetch data in
    // the database, but also download the crates.
    if let Some(metadata) = synced
        && args.download_on_update
    {
        predownload_crates(&metadata, args).await;
    }
}

/// Download the versions into the cache, except for those the filters deny.
async fn predownload_crates(metadata: &[IndexMetadata], args: &CratesIoPrefetchArgs) {
    for idx in metadata {
        let Ok(version) = Version::try_from(idx.vers.as_str()) else {
            warn!(
                "Skipping download of crate {} with the invalid version {}",
                idx.name, idx.vers
            );
            continue;
        };
        if is_denied(idx, &version, args).await {
            trace!(
                "Crate {} version {} is denied by the filters, skipping download",
                idx.name, idx.vers
            );
        } else {
            predownload_crate(idx, &version, args).await;
        }
    }
}

/// Whether the crates.io filters deny the download of the version.
async fn is_denied(idx: &IndexMetadata, version: &Version, args: &CratesIoPrefetchArgs) -> bool {
    if args.filters.is_empty() {
        return false;
    }
    let name = OriginalName::from_unchecked(idx.name.clone());
    let license = if args.filters.needs_license(&name) {
        match args
            .db
            .get_cratesio_version_meta(&name.to_canonical(), version)
            .await
        {
            Ok(meta) => meta.and_then(|m| m.license),
            Err(e) => {
                error!(
                    "Could not get license of crate {} version {}: {e}",
                    idx.name, idx.vers
                );
                None
            }
        }
    } else {
        None
    };
    let verdict = args.filters.check(&CrateInfo {
        name: &name,
        version,
        license: license.as_deref(),
        pubtime: idx.pubtime,
    });
    verdict != Verdict::Allow
}

async fn predownload_crate(idx: &IndexMetadata, version: &Version, args: &CratesIoPrefetchArgs) {
    let name = OriginalName::from_unchecked(idx.name.clone());

    match args.storage.exists(&name, version).await {
        Ok(true) => {
            trace!(
                "Crate {} version {} already exists in storage, skipping download",
                idx.name, idx.vers
            );
        }
        Ok(false) => {
            trace!("Downloading version {} for crate {}", idx.vers, idx.name);
            match download_crate(
                get_client(&args.proxy_settings),
                &idx.name,
                &idx.vers,
                &args.url,
            )
            .await
            {
                Ok(crate_data) if !has_checksum(&crate_data, &idx.cksum) => {
                    error!(
                        "Checksum mismatch for crate {} version {} from crates.io, not caching it",
                        idx.name, idx.vers
                    );
                }
                Ok(crate_data) => {
                    if let Err(e) = args.storage.put(&name, version, crate_data).await {
                        warn!(
                            "Could not save crate {} version {}: {e}",
                            idx.name, idx.vers
                        );
                    }
                }
                Err(e) => {
                    error!(
                        "Could not download crate {} version {}: {e}",
                        idx.name, idx.vers
                    );
                }
            }
        }
        Err(e) => {
            error!(
                "Could not check if crate {} version {} exists: {e}",
                idx.name, idx.vers
            );
        }
    }
}

/// Handle a received message. Returns the index metadata if the crate was
/// synced.
async fn handle_cratesio_prefetch_msg(
    msg: Result<CratesioPrefetchMsg, flume::RecvError>,
    args: &CratesIoPrefetchArgs,
) -> Option<Arc<[IndexMetadata]>> {
    match msg {
        Ok(CratesioPrefetchMsg::Insert(msg)) => {
            trace!("Inserting prefetch data from crates.io for {}", msg.name);
            let date = chrono::Utc::now().to_rfc3339();
            args.cache.insert(msg.name.clone(), date).await;
            args.sync
                .sync(
                    &msg.name,
                    SyncSource::Index {
                        etag: msg.etag,
                        last_modified: msg.last_modified,
                        data: msg.data,
                    },
                )
                .await
                .written()
        }
        Ok(CratesioPrefetchMsg::Update(msg)) => {
            trace!("Updating prefetch data for {}", msg.name);
            if let Some(date) = args.cache.get(&msg.name).await {
                trace!("No update needed for {}. Last update: {date}", msg.name);
                None
            } else {
                args.cache
                    .insert(msg.name.clone(), chrono::Utc::now().to_rfc3339())
                    .await;
                args.sync
                    .sync(
                        &msg.name,
                        SyncSource::Refresh {
                            etag: msg.etag,
                            last_modified: msg.last_modified,
                        },
                    )
                    .await
                    .written()
            }
        }
        Ok(CratesioPrefetchMsg::IncDownloadCnt(msg)) => {
            trace!(
                "Incrementing download count for {} {}",
                msg.name, msg.version
            );
            args.db
                .increase_cached_download_counter(&msg.name, &msg.version)
                .await
                .unwrap_or_else(|e| warn!("Failed to increase download counter: {e}"));
            None
        }
        Err(e) => {
            error!("Could not receive prefetch message: {e}");
            None
        }
    }
}

async fn fetch_cratesio_prefetch(
    name: OriginalName,
    index_url: &BaseUrl,
    sender: &flume::Sender<CratesioPrefetchMsg>,
    proxy_settings: &kellnr_settings::Proxy,
) -> Result<Prefetch, StatusCode> {
    let url = index_url.join(&crate_sub_path(&name));

    let response = get_client(proxy_settings).get(url).send().await;

    match response {
        Ok(r) => {
            match r.status() {
                status @ (StatusCode::NOT_FOUND
                | StatusCode::GONE
                | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS) => Err(status),

                StatusCode::OK => {
                    let headers = r.headers();
                    let etag = headers
                        .get("ETag")
                        .map(|h| h.to_str().unwrap_or_default().to_string());
                    let last_modified = headers
                        .get("Last-Modified")
                        .map(|h| h.to_str().unwrap_or_default().to_string());

                    let data = r.text().await.map_err(|e| {
                        error!("Could not read prefetch data of {name} from crates.io: {e}");
                        StatusCode::BAD_GATEWAY
                    })?;

                    let prefetch = Prefetch {
                        etag: etag.clone().unwrap_or_default(),
                        last_modified: last_modified.clone().unwrap_or_default(),
                        data: data.clone().into_bytes(),
                    };

                    // Send a message to the prefetch thread to asynchronously update the database.
                    // Else we need to wait for the database to update before we can return the response,
                    // which would take a long time.
                    sender
                        .send(CratesioPrefetchMsg::Insert(InsertData {
                            name,
                            etag,
                            last_modified,
                            data,
                        }))
                        .map_err(|e| {
                            error!("Could not send prefetch message: {e}");
                            StatusCode::INTERNAL_SERVER_ERROR
                        })?;

                    Ok(prefetch)
                }
                // A bad gateway lets cargo retry the request.
                s => {
                    error!("Unexpected status code from crates.io for {name}: {s}");
                    Err(StatusCode::BAD_GATEWAY)
                }
            }
        }
        Err(e) => {
            error!("Error fetching prefetch data from crates.io: {e}");
            Err(StatusCode::BAD_GATEWAY)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::mem;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, header};
    use axum::routing::get;
    use http_body_util::BodyExt;
    use kellnr_db::test_utils::test_drop_table;
    use kellnr_filter::IndexFilters;
    use kellnr_http::state::AppStateData;
    use kellnr_http::test_support::{TestServer, closed_port_url, sqlite_test_state};
    use kellnr_settings::Protocol;
    use kellnr_test_db::TestDb;
    use reqwest::Url;
    use tower::ServiceExt;

    use super::*;

    /// Stores the index of the crates.io crate `name` with one version and
    /// `etag` and `last_modified` as validators.
    async fn add_cached_crate(db: &TestDb, name: &str, etag: &str, last_modified: &str) {
        let index = IndexMetadata {
            name: name.to_string(),
            vers: "1.0.0".to_string(),
            deps: vec![],
            cksum: "cksum".to_string(),
            features: std::collections::BTreeMap::new(),
            features2: None,
            pubtime: None,
            yanked: false,
            links: None,
            v: Some(1),
            rust_version: None,
        };
        db.add_cratesio_prefetch_data(
            &OriginalName::try_from(name).unwrap(),
            etag,
            last_modified,
            None,
            &[index],
            &std::collections::HashMap::new(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn fetch_cratesio_prefetch_works() {
        let (app, _db) = app().await;
        let r = app
            .oneshot(
                Request::get("/api/v1/cratesio/ro/ck/rocket")
                    .header(header::IF_MODIFIED_SINCE, "date")
                    .header(header::ETAG, "etag")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = r.status();
        let prefetch = r.into_body().collect().await.unwrap().to_bytes();

        assert_eq!(status, StatusCode::OK);
        assert!(prefetch.len() > 500);
    }

    #[tokio::test]
    async fn fetch_cratesio_prefetch_404() {
        let (app, _db) = app().await;
        let r = app
            .oneshot(
                // URL points to crate that does not exist
                Request::get("/api/v1/cratesio/ro/ck/rock123456789")
                    .header(header::IF_MODIFIED_SINCE, "date")
                    .header(header::ETAG, "etag")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = r.status();
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn fetch_cratesio_prefetch_unreachable_upstream_is_bad_gateway() {
        let (sender, _receiver) = flume::unbounded::<CratesioPrefetchMsg>();
        let proxy = kellnr_settings::Proxy::default();
        let index_url = BaseUrl::new(Url::parse(&closed_port_url().await).unwrap()).unwrap();

        let result = fetch_cratesio_prefetch(
            OriginalName::try_from("rocket").unwrap(),
            &index_url,
            &sender,
            &proxy,
        )
        .await;

        assert_eq!(Err(StatusCode::BAD_GATEWAY), result);
    }

    #[tokio::test]
    async fn config_returns_config_json() {
        let (app, _db) = app().await;
        let r = app
            .oneshot(
                Request::get("/api/v1/cratesio/config.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let result_msg = r.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            r#"{"dl":"http://test.api.com:1234/api/v1/cratesio/dl","auth-required":false}"#,
            std::str::from_utf8(&result_msg).unwrap()
        );
    }

    fn conditional_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, "client-etag".parse().unwrap());
        headers.insert(header::IF_MODIFIED_SINCE, "client-date".parse().unwrap());
        headers
    }

    /// Requests the cached crate "rocket" with the client validators
    /// `client-etag` and `client-date` and returns the result and the update
    /// message sent to the prefetch worker.
    async fn sent_update(db: &TestDb) -> (Result<Prefetch, StatusCode>, UpdateData) {
        let (sender, receiver) = flume::unbounded::<CratesioPrefetchMsg>();
        let proxy = kellnr_settings::Proxy::default();

        let result = internal_prefetch_cratesio(
            OriginalName::try_from("rocket").unwrap(),
            conditional_headers(),
            &db.provider(),
            &sender,
            &proxy,
        )
        .await;

        let Ok(CratesioPrefetchMsg::Update(update)) = receiver.try_recv() else {
            panic!("Expected an update message");
        };
        (result, update)
    }

    #[tokio::test]
    async fn background_update_uses_stored_validators_when_stale() {
        let db = TestDb::sqlite().await;
        add_cached_crate(&db, "rocket", "stored-etag", "stored-date").await;

        let (result, update) = sent_update(&db).await;

        assert!(result.is_ok());
        assert_eq!(Some("stored-etag".to_string()), update.etag);
        assert_eq!(Some("stored-date".to_string()), update.last_modified);
    }

    #[tokio::test]
    async fn background_update_uses_stored_validators_when_up_to_date() {
        let db = TestDb::sqlite().await;
        add_cached_crate(&db, "rocket", "client-etag", "stored-date").await;

        let (result, update) = sent_update(&db).await;

        assert_eq!(Err(StatusCode::NOT_MODIFIED), result.map(|_| ()));
        assert_eq!(Some("client-etag".to_string()), update.etag);
        assert_eq!(Some("stored-date".to_string()), update.last_modified);
    }

    #[tokio::test]
    async fn update_round_backs_off_on_db_error() {
        let db = TestDb::sqlite().await;
        test_drop_table(&db, "cratesio_crate").await.unwrap();
        let (sender, _receiver) = flume::unbounded::<CratesioPrefetchMsg>();

        let next = queue_update_round(&*db, &sender).await;

        // Without a delay the update loop would spin.
        assert_eq!(UPDATE_LIST_RETRY_SECS, next);
    }

    async fn app() -> (Router, TestDb) {
        app_with(kellnr_settings::test_settings(), IndexFilters::default()).await
    }

    async fn app_with(
        mut settings: kellnr_settings::Settings,
        index_filters: IndexFilters,
    ) -> (Router, TestDb) {
        settings.origin = kellnr_settings::Origin {
            protocol: Protocol::Http,
            hostname: "test.api.com".to_string(),
            port: 1234,
            path: String::new(),
            cookie_secure: None,
        };

        let (state, db) = sqlite_test_state().await;
        let (sender, receiver) = flume::unbounded::<CratesioPrefetchMsg>();
        // Make receiver undroppable, else the sender will fail, as the receiver is dropped when
        // this function goes out of scope
        mem::forget(receiver);

        let cratesio_prefetch = Router::new()
            .route("/config.json", get(config_cratesio))
            .route("/{_}/{_}/{name}", get(prefetch_cratesio))
            .route("/{_}/{name}", get(prefetch_len2_cratesio));

        let state = AppStateData {
            settings: Arc::new(settings),
            cratesio_prefetch_sender: sender,
            index_filters: Arc::new(index_filters),
            ..state
        };

        let app = Router::new()
            .nest("/api/v1/cratesio", cratesio_prefetch)
            .with_state(state);
        (app, db)
    }

    mod index_filter {
        use std::sync::atomic::AtomicBool;

        use axum::response::Response;
        use kellnr_filter::IndexFilter;

        use super::*;

        const STORED_ETAG: &str = "\"stored-etag\"";
        const STORED_DATE: &str = "Mon, 02 Nov 2026 10:00:00 GMT";

        /// Leaves out the version 2.0.0, unless `hide` is switched off.
        struct HideTwo {
            hide: AtomicBool,
        }

        impl IndexFilter for HideTwo {
            fn name(&self) -> &'static str {
                "hide-two"
            }

            fn keep(&self, entry: &IndexMetadata) -> bool {
                entry.vers != "2.0.0" || !self.hide.load(Ordering::SeqCst)
            }
        }

        fn hide_two() -> Arc<HideTwo> {
            Arc::new(HideTwo {
                hide: AtomicBool::new(true),
            })
        }

        fn filters(filter: Arc<HideTwo>) -> IndexFilters {
            IndexFilters {
                cratesio: IndexFilterChain::new(vec![filter]),
            }
        }

        fn entry(name: &str, vers: &str) -> IndexMetadata {
            IndexMetadata {
                name: name.to_string(),
                vers: vers.to_string(),
                deps: vec![],
                cksum: "cksum".to_string(),
                features: std::collections::BTreeMap::new(),
                features2: None,
                pubtime: None,
                yanked: false,
                links: None,
                v: Some(1),
                rust_version: None,
            }
        }

        async fn cache(db: &TestDb, name: &str, versions: &[&str]) {
            let entries: Vec<_> = versions.iter().map(|v| entry(name, v)).collect();
            cache_entries(db, name, &entries).await;
        }

        async fn cache_entries(db: &TestDb, name: &str, entries: &[IndexMetadata]) {
            db.add_cratesio_prefetch_data(
                &OriginalName::try_from(name).unwrap(),
                STORED_ETAG,
                STORED_DATE,
                None,
                entries,
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();
        }

        /// A Kellnr with the index filter `filter` and "rocket" 1.0.0 and
        /// 2.0.0 cached.
        async fn kellnr(filters: IndexFilters) -> (Router, TestDb) {
            let (app, db) = app_with(kellnr_settings::test_settings(), filters).await;
            cache(&db, "rocket", &["1.0.0", "2.0.0"]).await;
            (app, db)
        }

        async fn get_index(
            app: &Router,
            path: &str,
            headers: &[(header::HeaderName, &str)],
        ) -> Response {
            let mut request = Request::get(format!("/api/v1/cratesio/{path}"));
            for (name, value) in headers {
                request = request.header(name, *value);
            }
            app.clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap()
        }

        fn header_of<'a>(r: &'a Response, name: &header::HeaderName) -> Option<&'a str> {
            r.headers().get(name).map(|v| v.to_str().unwrap())
        }

        async fn versions(r: Response) -> Vec<String> {
            let body = r.into_body().collect().await.unwrap().to_bytes();
            std::str::from_utf8(&body)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str::<IndexMetadata>(l).unwrap().vers)
                .collect()
        }

        #[tokio::test]
        async fn left_out_versions_are_not_served() {
            let (app, _db) = kellnr(filters(hide_two())).await;

            let r = get_index(&app, "ro/ck/rocket", &[]).await;

            assert_eq!(StatusCode::OK, r.status());
            assert_eq!(None, header_of(&r, &header::LAST_MODIFIED));
            let etag = header_of(&r, &header::ETAG).unwrap().to_string();
            let body = r.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(quote_etag(&sha256::digest(body.as_ref())), etag);
            let lines: Vec<_> = std::str::from_utf8(&body).unwrap().lines().collect();
            assert_eq!(1, lines.len());
            assert!(lines[0].contains(r#""vers":"1.0.0""#));
        }

        #[tokio::test]
        async fn only_the_etag_of_the_filtered_entry_is_not_modified() {
            let (app, _db) = kellnr(filters(hide_two())).await;
            let filtered = get_index(&app, "ro/ck/rocket", &[]).await;
            let etag = header_of(&filtered, &header::ETAG).unwrap().to_string();

            let r = get_index(&app, "ro/ck/rocket", &[(header::IF_NONE_MATCH, &etag)]).await;
            assert_eq!(StatusCode::NOT_MODIFIED, r.status());

            // A client that cached the unfiltered entry gets the filtered one
            let r = get_index(
                &app,
                "ro/ck/rocket",
                &[(header::IF_NONE_MATCH, STORED_ETAG)],
            )
            .await;
            assert_eq!(StatusCode::OK, r.status());
            assert_eq!(vec!["1.0.0"], versions(r).await);

            // A date cannot tell whether a filter decides differently since
            let r = get_index(
                &app,
                "ro/ck/rocket",
                &[(header::IF_MODIFIED_SINCE, "Thu, 01 Jan 2099 00:00:00 GMT")],
            )
            .await;
            assert_eq!(StatusCode::OK, r.status());
        }

        #[tokio::test]
        async fn changed_filter_decision_is_served_although_the_cache_did_not_change() {
            let filter = hide_two();
            let (app, _db) = kellnr(filters(filter.clone())).await;
            let filtered = get_index(&app, "ro/ck/rocket", &[]).await;
            let etag = header_of(&filtered, &header::ETAG).unwrap().to_string();

            // E.g. a version that got old enough
            filter.hide.store(false, Ordering::SeqCst);
            let r = get_index(&app, "ro/ck/rocket", &[(header::IF_NONE_MATCH, &etag)]).await;

            assert_eq!(StatusCode::OK, r.status());
            assert_ne!(Some(etag.as_str()), header_of(&r, &header::ETAG));
            assert_eq!(vec!["1.0.0", "2.0.0"], versions(r).await);
        }

        #[tokio::test]
        async fn crate_without_kept_versions_is_not_found() {
            let (app, db) = kellnr(filters(hide_two())).await;
            cache(&db, "two", &["2.0.0"]).await;

            let r = get_index(&app, "3/t/two", &[]).await;

            assert_eq!(StatusCode::NOT_FOUND, r.status());
        }

        #[tokio::test]
        async fn without_index_filters_the_cached_entry_is_served() {
            let (app, _db) = kellnr(IndexFilters::default()).await;

            let r = get_index(&app, "ro/ck/rocket", &[]).await;
            assert_eq!(StatusCode::OK, r.status());
            assert_eq!(Some(STORED_ETAG), header_of(&r, &header::ETAG));
            assert_eq!(Some(STORED_DATE), header_of(&r, &header::LAST_MODIFIED));
            assert_eq!(vec!["1.0.0", "2.0.0"], versions(r).await);

            let r = get_index(
                &app,
                "ro/ck/rocket",
                &[(header::IF_NONE_MATCH, STORED_ETAG)],
            )
            .await;
            assert_eq!(StatusCode::NOT_MODIFIED, r.status());
        }

        #[tokio::test]
        async fn index_fetched_from_cratesio_is_filtered_too() {
            let index = format!(
                "{}\n{}\n",
                serde_json::to_string(&entry("rocket", "1.0.0")).unwrap(),
                serde_json::to_string(&entry("rocket", "2.0.0")).unwrap(),
            );
            let server = TestServer::start(
                Router::new().route("/index/{a}/{b}/{name}", get(move || async move { index })),
            )
            .await;
            let settings = kellnr_settings::Settings {
                proxy: server.cratesio_proxy(),
                ..kellnr_settings::test_settings()
            };
            let (app, _db) = app_with(settings, filters(hide_two())).await;

            let r = get_index(&app, "ro/ck/rocket", &[]).await;

            assert_eq!(StatusCode::OK, r.status());
            assert_eq!(vec!["1.0.0"], versions(r).await);
        }

        #[tokio::test]
        async fn min_release_age_hides_young_versions() {
            let settings = kellnr_settings::Settings {
                cratesio_filter: kellnr_settings::CratesioFilter {
                    min_release_age_seconds: 3 * 86_400,
                    ..kellnr_settings::CratesioFilter::default()
                },
                ..kellnr_settings::test_settings()
            };
            let filters = IndexFilters::from_settings(&settings).unwrap();
            let (app, db) = app_with(settings, filters).await;
            let published = |name, vers, days_ago| IndexMetadata {
                pubtime: Some(chrono::Utc::now() - chrono::TimeDelta::days(days_ago)),
                ..entry(name, vers)
            };
            cache_entries(
                &db,
                "rocket",
                &[
                    published("rocket", "1.0.0", 10),
                    entry("rocket", "1.1.0"),
                    published("rocket", "2.0.0", 1),
                ],
            )
            .await;
            cache_entries(&db, "fresh", &[published("fresh", "0.1.0", 1)]).await;

            // Old enough and without a publish time are served
            let r = get_index(&app, "ro/ck/rocket", &[]).await;
            assert_eq!(StatusCode::OK, r.status());
            assert_eq!(None, header_of(&r, &header::LAST_MODIFIED));
            assert_eq!(vec!["1.0.0", "1.1.0"], versions(r).await);

            // No version is old enough
            let r = get_index(&app, "fr/es/fresh", &[]).await;
            assert_eq!(StatusCode::NOT_FOUND, r.status());
        }
    }

    mod worker {
        use std::collections::HashMap;
        use std::sync::Mutex;

        use axum::extract::{Path as AxumPath, Query};
        use axum::response::IntoResponse;
        use kellnr_cratesio_sync::SyncConfig;
        use kellnr_settings::CratesioFilter;
        use kellnr_storage::cached_crate_storage::DynStorage;
        use kellnr_storage::fs_storage::FSStorage;

        use super::*;

        const CRATE: &[u8] = b"crate bytes";
        /// Versions of the crate "upstream" with their license.
        const VERSIONS: &[(&str, &str)] = &[("1.0.0", "MIT"), ("1.1.0", "GPL-3.0-only")];

        #[derive(Default)]
        struct Upstream {
            index_calls: AtomicUsize,
            api_calls: AtomicUsize,
            downloads: Mutex<Vec<String>>,
        }

        fn index() -> String {
            let cksum = sha256::digest(CRATE);
            VERSIONS
                .iter()
                .map(|(vers, _)| {
                    format!(
                        r#"{{"name":"upstream","vers":"{vers}","deps":[],"cksum":"{cksum}","features":{{}},"yanked":false}}"#
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        }

        /// A fake crates.io with the index, the API and downloads of "upstream".
        async fn fake_cratesio(upstream: Arc<Upstream>) -> TestServer {
            let (index_up, api_up, versions_up, dl_up) = (
                upstream.clone(),
                upstream.clone(),
                upstream.clone(),
                upstream,
            );
            let app = Router::new()
                .route(
                    "/index/{a}/{b}/{name}",
                    get(move || {
                        let upstream = index_up.clone();
                        async move {
                            upstream.index_calls.fetch_add(1, Ordering::SeqCst);
                            ([(header::ETAG, "etag")], index())
                        }
                    }),
                )
                .route(
                    "/api/{name}",
                    get(move || {
                        let upstream = api_up.clone();
                        async move {
                            upstream.api_calls.fetch_add(1, Ordering::SeqCst);
                            serde_json::json!({"crate": {"description": null}}).to_string()
                        }
                    }),
                )
                .route(
                    "/api/{name}/versions",
                    get(move |Query(query): Query<Vec<(String, String)>>| {
                        let upstream = versions_up.clone();
                        async move {
                            upstream.api_calls.fetch_add(1, Ordering::SeqCst);
                            let versions: Vec<_> = VERSIONS
                                .iter()
                                .filter(|(num, _)| query.iter().any(|(k, v)| k == "nums[]" && v == num))
                                .map(|(num, license)| serde_json::json!({"num": num, "license": license}))
                                .collect();
                            serde_json::json!({"versions": versions}).to_string()
                        }
                    }),
                )
                .route(
                    "/dl/{name}/{version}/download",
                    get(move |AxumPath((_, version)): AxumPath<(String, String)>| {
                        let upstream = dl_up.clone();
                        async move {
                            upstream.downloads.lock().unwrap().push(version);
                            CRATE.into_response()
                        }
                    }),
                );
            TestServer::start(app).await
        }

        fn license_filter() -> FilterChain {
            FilterChain::cratesio(&CratesioFilter {
                license_enabled: true,
                license_allowed: vec!["MIT".to_string()],
                ..CratesioFilter::default()
            })
            .unwrap()
        }

        /// The licenses of "upstream" as `VERSIONS` lists them.
        fn licenses() -> HashMap<String, String> {
            VERSIONS
                .iter()
                .map(|(vers, license)| ((*vers).to_string(), (*license).to_string()))
                .collect()
        }

        /// The license stored for a version of "upstream".
        async fn stored_license(worker: &Worker, version: &str) -> Option<String> {
            worker
                .db
                .get_cratesio_version_meta(
                    &upstream_name().to_canonical(),
                    &Version::try_from(version).unwrap(),
                )
                .await
                .unwrap()
                .and_then(|meta| meta.license)
        }

        struct Worker {
            args: CratesIoPrefetchArgs,
            sender: flume::Sender<CratesioPrefetchMsg>,
            db: TestDb,
            _data_dir: tempfile::TempDir,
        }

        async fn worker(proxy: &kellnr_settings::Proxy, filters: FilterChain) -> Worker {
            let data_dir = tempfile::tempdir().unwrap();
            let settings = kellnr_settings::test_settings_in(data_dir.path());
            let storage =
                Box::new(FSStorage::new(&settings.crates_io_path()).unwrap()) as DynStorage;
            let test_db = TestDb::sqlite().await;
            let db = test_db.provider();
            let (sender, recv) = flume::unbounded();
            let storage = Arc::new(CratesIoCrateStorage::new(&settings, storage));
            let args = CratesIoPrefetchArgs {
                db: db.clone(),
                cache: Cache::builder().build(),
                recv,
                download_on_update: true,
                url: proxy.download_url().unwrap(),
                storage: storage.clone(),
                proxy_settings: Arc::new(proxy.clone()),
                sync: CratesioSync::new(SyncConfig {
                    db,
                    client: Client::new(),
                    proxy,
                    storage,
                    filters: filters.clone(),
                }),
                filters,
            };
            Worker {
                args,
                sender,
                db: test_db,
                _data_dir: data_dir,
            }
        }

        fn upstream_name() -> OriginalName {
            OriginalName::try_from("upstream").unwrap()
        }

        fn metadata() -> Vec<IndexMetadata> {
            index()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }

        async fn is_cached(worker: &Worker, version: &str) -> bool {
            worker
                .args
                .storage
                .exists(&upstream_name(), &Version::try_from(version).unwrap())
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn predownload_skips_versions_denied_by_filters() {
            let upstream = Arc::new(Upstream::default());
            let server = fake_cratesio(upstream.clone()).await;
            let proxy = server.cratesio_proxy();
            let filters = FilterChain::cratesio(&CratesioFilter {
                license_enabled: true,
                license_allowed: vec!["MIT".to_string()],
                ..CratesioFilter::default()
            })
            .unwrap();
            let worker = worker(&proxy, filters).await;
            worker
                .db
                .add_cratesio_prefetch_data(
                    &upstream_name(),
                    "etag",
                    "",
                    None,
                    &metadata(),
                    &licenses(),
                )
                .await
                .unwrap();

            predownload_crates(&metadata(), &worker.args).await;

            assert_eq!(vec!["1.0.0"], *upstream.downloads.lock().unwrap());
            assert!(is_cached(&worker, "1.0.0").await);
            assert!(!is_cached(&worker, "1.1.0").await);
        }

        #[tokio::test]
        async fn predownload_skips_versions_younger_than_the_min_release_age() {
            let upstream = Arc::new(Upstream::default());
            let server = fake_cratesio(upstream.clone()).await;
            let proxy = server.cratesio_proxy();
            let filters = FilterChain::cratesio(&CratesioFilter {
                min_release_age_seconds: 3 * 86_400,
                ..CratesioFilter::default()
            })
            .unwrap();
            let worker = worker(&proxy, filters).await;
            // The publish time comes from the index entry
            let mut metadata = metadata();
            metadata[0].pubtime = Some(chrono::Utc::now() - chrono::TimeDelta::days(4));
            metadata[1].pubtime = Some(chrono::Utc::now() - chrono::TimeDelta::hours(1));

            predownload_crates(&metadata, &worker.args).await;

            assert_eq!(vec!["1.0.0"], *upstream.downloads.lock().unwrap());
            assert!(is_cached(&worker, "1.0.0").await);
            assert!(!is_cached(&worker, "1.1.0").await);
        }

        #[tokio::test]
        async fn predownload_without_filters_downloads_all_versions() {
            let upstream = Arc::new(Upstream::default());
            let server = fake_cratesio(upstream.clone()).await;
            let proxy = server.cratesio_proxy();
            let worker = worker(&proxy, FilterChain::default()).await;

            predownload_crates(&metadata(), &worker.args).await;

            assert!(is_cached(&worker, "1.0.0").await);
            assert!(is_cached(&worker, "1.1.0").await);
        }

        #[tokio::test]
        async fn insert_message_syncs_the_index_it_carries() {
            let upstream = Arc::new(Upstream::default());
            let server = fake_cratesio(upstream.clone()).await;
            let proxy = server.cratesio_proxy();
            let worker = worker(&proxy, license_filter()).await;

            worker
                .sender
                .send(CratesioPrefetchMsg::Insert(InsertData {
                    name: upstream_name(),
                    etag: Some("etag".to_string()),
                    last_modified: None,
                    data: index(),
                }))
                .unwrap();
            let synced =
                handle_cratesio_prefetch_msg(worker.args.recv.recv_async().await, &worker.args)
                    .await;

            assert_eq!(2, synced.unwrap().len());
            // The index came with the message, only the API is called for the
            // description and the licenses
            assert_eq!(0, upstream.index_calls.load(Ordering::SeqCst));
            assert_eq!(2, upstream.api_calls.load(Ordering::SeqCst));
            assert_eq!(
                Some("MIT"),
                stored_license(&worker, "1.0.0").await.as_deref()
            );
            assert_eq!(
                Some("GPL-3.0-only"),
                stored_license(&worker, "1.1.0").await.as_deref()
            );
        }

        #[tokio::test]
        async fn update_message_refreshes_once_within_the_cache_timeout() {
            let upstream = Arc::new(Upstream::default());
            let server = fake_cratesio(upstream.clone()).await;
            let proxy = server.cratesio_proxy();
            let worker = worker(&proxy, license_filter()).await;
            let update = || {
                CratesioPrefetchMsg::Update(UpdateData {
                    name: upstream_name(),
                    etag: Some("old-etag".to_string()),
                    last_modified: None,
                })
            };

            worker.sender.send(update()).unwrap();
            let first =
                handle_cratesio_prefetch_msg(worker.args.recv.recv_async().await, &worker.args)
                    .await;
            worker.sender.send(update()).unwrap();
            let second =
                handle_cratesio_prefetch_msg(worker.args.recv.recv_async().await, &worker.args)
                    .await;

            assert_eq!(2, first.unwrap().len());
            assert!(second.is_none());
            assert_eq!(1, upstream.index_calls.load(Ordering::SeqCst));
            assert_eq!(
                Some("MIT"),
                stored_license(&worker, "1.0.0").await.as_deref()
            );
        }
    }

    fn update_msg(name: &str) -> CratesioPrefetchMsg {
        CratesioPrefetchMsg::Update(UpdateData {
            name: OriginalName::from_unchecked(name.to_string()),
            etag: None,
            last_modified: None,
        })
    }

    #[tokio::test]
    async fn update_round_queues_all_cached_crates() {
        let db = TestDb::sqlite().await;
        add_cached_crate(&db, "aaa", "etag", "date").await;
        add_cached_crate(&db, "bbb", "etag", "date").await;
        let (sender, receiver) = flume::unbounded();

        let next = queue_update_round(&*db, &sender).await;

        assert_eq!(UPDATE_INTERVAL_SECS, next);
        assert_eq!(2, receiver.len());
    }

    #[tokio::test]
    async fn update_round_is_postponed_while_the_previous_one_is_queued() {
        let db = TestDb::sqlite().await;
        add_cached_crate(&db, "aaa", "etag", "date").await;
        let (sender, receiver) = flume::unbounded();
        sender.send(update_msg("still-queued")).unwrap();

        let next = queue_update_round(&*db, &sender).await;

        assert_eq!(UPDATE_LIST_RETRY_SECS, next);
        assert_eq!(1, receiver.len());
    }
}
