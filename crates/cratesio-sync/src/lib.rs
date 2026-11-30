//! Keeps the cached crates.io metadata of a crate in the database up to date:
//! the index (with the checksums) and, from the crates.io API, the description
//! and, if a download filter needs it, the license of each version.
//!
//! The API requests are kept small, as crates.io asks for in its data access
//! policy: the crate is requested without its versions, and licenses only for
//! the versions that have none stored, as a published license cannot change.
//!
//! All writers go through [`CratesioSync`], which runs at most one sync per
//! crate at a time. Callers that arrive while a sync of the same crate is
//! running wait for it instead of starting another one. This lets a download
//! wait until the checksum and license of its version are known.

pub mod cratesio_downloader;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use kellnr_common::base_url::{BaseUrl, BaseUrlError};
use kellnr_common::canonical_name::CanonicalName;
use kellnr_common::index_metadata::IndexMetadata;
use kellnr_common::license::UNKNOWN_LICENSE;
use kellnr_common::original_name::OriginalName;
use kellnr_common::version::Version;
use kellnr_db::DbProvider;
use kellnr_db::provider::{CachedCratesioVersion, DbResult, PrefetchState};
use kellnr_filter::FilterChain;
use kellnr_storage::cratesio_crate_storage::CratesIoCrateStorage;
use reqwest::{Client, RequestBuilder, Response, StatusCode, Url};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tracing::{error, info, trace, warn};

/// Tries of a request to crates.io that fails with a transport error, 429 or
/// a server error, with a backoff between them that starts at
/// `RETRY_BASE_DELAY` and doubles.
const MAX_TRIES: u32 = 3;
const RETRY_BASE_DELAY: Duration = Duration::from_millis(500);
/// Upper bound for the wait between tries, also if crates.io asks for a longer
/// one with `Retry-After`.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);
/// Versions whose license is requested with one request, the page size limit
/// of the crates.io API.
const LICENSES_PER_REQUEST: usize = 100;

/// Where the index data of a sync comes from.
pub enum SyncSource {
    /// The index was already fetched, e.g. to answer cargo. Nothing is done if
    /// the database already holds it.
    Index {
        etag: Option<String>,
        last_modified: Option<String>,
        data: String,
    },
    /// Fetch the index with the stored validators. Nothing is done if it did
    /// not change upstream.
    Refresh {
        etag: Option<String>,
        last_modified: Option<String>,
    },
    /// Fetch the index unconditionally, e.g. because the checksum or license
    /// of a version is missing.
    Fetch,
}

/// The result of a sync.
#[derive(Debug, Clone)]
pub enum SyncOutcome {
    /// The index metadata was written to the database.
    Written(Arc<[IndexMetadata]>),
    /// The stored index is up to date, nothing was written.
    Unchanged,
    /// The crate does not exist on crates.io. With
    /// `proxy.remove_deleted_versions`, it was removed from the cache.
    NotFound,
    /// The sync failed, the error was logged.
    Failed,
}

impl SyncOutcome {
    /// The index metadata if it was written.
    pub fn written(self) -> Option<Arc<[IndexMetadata]>> {
        match self {
            Self::Written(metadata) => Some(metadata),
            Self::Unchanged | Self::NotFound | Self::Failed => None,
        }
    }
}

type Job = Shared<BoxFuture<'static, SyncOutcome>>;

#[derive(Clone)]
pub struct CratesioSync {
    inner: Arc<Inner>,
}

/// What a [`CratesioSync`] syncs with and into.
pub struct SyncConfig<'a> {
    pub db: Arc<dyn DbProvider>,
    pub client: Client,
    pub proxy: &'a kellnr_settings::Proxy,
    /// The cached `.crate` files, to remove those deleted upstream.
    pub storage: Arc<CratesIoCrateStorage>,
    /// The crates.io download filters. Licenses are fetched only for crates
    /// whose downloads a filter checks by license.
    pub filters: FilterChain,
}

struct Inner {
    db: Arc<dyn DbProvider>,
    client: Client,
    storage: Arc<CratesIoCrateStorage>,
    remove_deleted: bool,
    /// An error only if the proxy is disabled, see [`kellnr_settings::Proxy::validate`].
    index_url: Result<BaseUrl, BaseUrlError>,
    api_url: Result<BaseUrl, BaseUrlError>,
    running: Mutex<HashMap<CanonicalName, Job>>,
    retry_base_delay: Duration,
    filters: FilterChain,
    licenses_per_request: usize,
}

impl CratesioSync {
    pub fn new(config: SyncConfig) -> Self {
        Self::with_retry_base_delay(config, RETRY_BASE_DELAY)
    }

    /// Like [`Self::new`], with another first wait between tries, e.g. to keep
    /// tests of failing upstreams fast.
    pub fn with_retry_base_delay(config: SyncConfig, retry_base_delay: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                db: config.db,
                client: config.client,
                storage: config.storage,
                remove_deleted: config.proxy.remove_deleted_versions,
                index_url: config.proxy.index_url(),
                api_url: config.proxy.api_url(),
                running: Mutex::new(HashMap::new()),
                retry_base_delay,
                filters: config.filters,
                licenses_per_request: LICENSES_PER_REQUEST,
            }),
        }
    }

    /// Fetches the license of a cached version and stores it, without a sync
    /// of the crate. `None` if it could not be fetched; the error is logged.
    pub async fn fetch_license(&self, name: &OriginalName, version: &Version) -> Option<String> {
        let license = match self.inner.fetch_license(name, version).await {
            Ok(license) => license,
            Err(e) => {
                warn!("Could not fetch the license of {name}@{version} from crates.io: {e}");
                return None;
            }
        };
        if let Err(e) = self
            .inner
            .db
            .set_cratesio_license(&name.to_canonical(), version, &license)
            .await
        {
            error!("Could not store the license of {name}@{version}: {e}");
        }
        Some(license)
    }

    /// Sync the crate, or wait for the sync of it that is already running, in
    /// which case `source` is not used.
    pub async fn sync(&self, name: &OriginalName, source: SyncSource) -> SyncOutcome {
        let key = name.to_canonical();
        let job = {
            let mut running = self
                .inner
                .running
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(job) = running.get(&key) {
                trace!("Waiting for the running crates.io sync of {name}");
                job.clone()
            } else {
                // Spawned, so the sync finishes even if all callers go away.
                let inner = self.inner.clone();
                let name = name.clone();
                let task_key = key.clone();
                let task = tokio::spawn(async move {
                    let _done = RemoveOnDrop {
                        inner: inner.clone(),
                        key: task_key,
                    };
                    inner.run(&name, source).await
                });
                let job = async move { task.await.unwrap_or(SyncOutcome::Failed) }
                    .boxed()
                    .shared();
                running.insert(key, job.clone());
                job
            }
        };
        job.await
    }
}

/// Removes a finished sync from the running ones. On drop, so a sync that
/// panics does not block all later syncs of its crate.
struct RemoveOnDrop {
    inner: Arc<Inner>,
    key: CanonicalName,
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        self.inner
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

struct IndexData {
    etag: Option<String>,
    last_modified: Option<String>,
    data: String,
}

impl Inner {
    async fn run(&self, name: &OriginalName, source: SyncSource) -> SyncOutcome {
        let index = match source {
            SyncSource::Index {
                etag,
                last_modified,
                data,
            } => {
                if self
                    .is_stored(name, etag.clone(), last_modified.clone())
                    .await
                {
                    trace!("crates.io index of {name} is already stored");
                    return SyncOutcome::Unchanged;
                }
                IndexData {
                    etag,
                    last_modified,
                    data,
                }
            }
            SyncSource::Refresh {
                etag,
                last_modified,
            } => match self.fetch_index(name, etag, last_modified).await {
                Ok(index) => index,
                Err(outcome) => return self.not_written(name, outcome).await,
            },
            SyncSource::Fetch => match self.fetch_index(name, None, None).await {
                Ok(index) => index,
                Err(outcome) => return self.not_written(name, outcome).await,
            },
        };

        let Some(metadata) = parse_index(name, &index.data) else {
            return SyncOutcome::Failed;
        };
        // An API failure must not keep the index and checksums from being
        // written. The licenses stay unknown and are fetched on the next sync.
        let info = self.fetch_crate_info(name, &metadata).await;

        match self
            .db
            .add_cratesio_prefetch_data(
                name,
                &index.etag.unwrap_or_default(),
                &index.last_modified.unwrap_or_default(),
                info.description,
                &metadata,
                &info.licenses,
            )
            .await
        {
            Ok(_) => {
                if self.remove_deleted {
                    let upstream: Vec<String> = metadata.iter().map(|m| m.vers.clone()).collect();
                    let removed = self
                        .db
                        .remove_deleted_cratesio_versions(name, &upstream)
                        .await;
                    self.remove_cached_crates(name, removed).await;
                }
                SyncOutcome::Written(metadata.into())
            }
            Err(e) => {
                error!(
                    "Could not insert prefetch data from crates.io into database for {name}: {e}"
                );
                SyncOutcome::Failed
            }
        }
    }

    /// The outcome of a sync that fetched no index. A crate that crates.io
    /// does not know (anymore) is removed from the cache, if configured.
    async fn not_written(&self, name: &OriginalName, outcome: SyncOutcome) -> SyncOutcome {
        if self.remove_deleted && matches!(outcome, SyncOutcome::NotFound) {
            let removed = self.db.delete_cratesio_crate(name).await;
            self.remove_cached_crates(name, removed).await;
        }
        outcome
    }

    /// Deletes the cached `.crate` files of the versions removed from the
    /// cached index.
    async fn remove_cached_crates(
        &self,
        name: &OriginalName,
        removed: DbResult<Vec<CachedCratesioVersion>>,
    ) {
        let removed = match removed {
            Ok(removed) => removed,
            Err(e) => {
                error!("Could not remove the deleted versions of {name} from the cache: {e}");
                return;
            }
        };
        for krate in removed {
            info!(
                "Removed {}@{} from the cache, it was deleted from crates.io",
                krate.name, krate.version
            );
            let Ok(version) = Version::try_from(krate.version.as_str()) else {
                // Never downloaded, as the version is invalid
                continue;
            };
            let deleted = match self.storage.exists(&krate.name, &version).await {
                Ok(true) => self.storage.delete(&krate.name, &version).await,
                Ok(false) => Ok(()),
                Err(e) => Err(e),
            };
            if let Err(e) = deleted {
                error!(
                    "Could not delete the cached crate file of {}@{}: {e}",
                    krate.name, krate.version
                );
            }
        }
    }

    async fn is_stored(
        &self,
        name: &OriginalName,
        etag: Option<String>,
        last_modified: Option<String>,
    ) -> bool {
        matches!(
            self.db
                .is_cratesio_cache_up_to_date(name, etag, last_modified)
                .await,
            Ok(PrefetchState::UpToDate { .. })
        )
    }

    /// The index of the crate, or the outcome of the sync if there is none
    /// to write.
    async fn fetch_index(
        &self,
        name: &OriginalName,
        etag: Option<String>,
        last_modified: Option<String>,
    ) -> Result<IndexData, SyncOutcome> {
        let url = match &self.index_url {
            Ok(index_url) => index_url.join(&crate_sub_path(name)),
            Err(e) => {
                error!("Could not build crates.io url for {name}: proxy.index {e}");
                return Err(SyncOutcome::Failed);
            }
        };

        let response =
            send_with_retries(&format!("index of {name}"), self.retry_base_delay, || {
                let mut request = self.client.get(url.clone());
                if let Some(etag) = etag.as_deref().filter(|e| !e.is_empty()) {
                    request = request.header("If-None-Match", etag);
                }
                if let Some(last_modified) = last_modified.as_deref().filter(|lm| !lm.is_empty()) {
                    request = request.header("If-Modified-Since", last_modified);
                }
                request
            })
            .await;
        let response = match response {
            Ok(response) => response,
            Err(e) => {
                error!("Could not fetch index from crates.io for {name}: {e}");
                return Err(SyncOutcome::Failed);
            }
        };

        match response.status() {
            StatusCode::NOT_MODIFIED => {
                trace!("Index not-modified for {name}");
                Err(SyncOutcome::Unchanged)
            }
            StatusCode::NOT_FOUND => {
                trace!("Index not found for {name}");
                Err(SyncOutcome::NotFound)
            }
            StatusCode::OK => {
                let headers = response.headers();
                let etag = headers
                    .get("ETag")
                    .map(|h| h.to_str().unwrap_or_default().to_string());
                let last_modified = headers
                    .get("Last-Modified")
                    .map(|h| h.to_str().unwrap_or_default().to_string());

                match response.text().await {
                    Ok(data) => Ok(IndexData {
                        etag,
                        last_modified,
                        data,
                    }),
                    Err(e) => {
                        error!("Could not read index from crates.io for {name}: {e}");
                        Err(SyncOutcome::Failed)
                    }
                }
            }
            s => {
                error!("Unexpected status code from crates.io for {name}: {s}");
                Err(SyncOutcome::Failed)
            }
        }
    }

    /// Description of the crate and the licenses of the versions in `index`
    /// that have none stored, if a filter needs them. Without the
    /// description, as the API failed, no licenses are requested.
    async fn fetch_crate_info(&self, name: &OriginalName, index: &[IndexMetadata]) -> CrateInfo {
        let description = match self.fetch_description(name).await {
            Ok(description) => description,
            Err(e) => {
                warn!("Could not fetch the description of {name} from crates.io: {e}");
                return CrateInfo::default();
            }
        };
        let licenses = if self.filters.needs_license(name) {
            self.fetch_missing_licenses(name, index).await
        } else {
            HashMap::new()
        };
        CrateInfo {
            description,
            licenses,
        }
    }

    /// The crate without its versions, which can be several MB.
    async fn fetch_description(&self, name: &OriginalName) -> Result<Option<String>, String> {
        #[derive(Deserialize)]
        struct Krate {
            description: Option<String>,
        }
        #[derive(Deserialize)]
        struct ApiCrate {
            #[serde(rename = "crate")]
            krate: Krate,
        }

        let mut url = self.api_endpoint(name)?;
        url.set_query(Some("include="));
        let api_crate: ApiCrate = self
            .get_json(&format!("crate info of {name}"), || {
                self.client.get(url.clone())
            })
            .await?;
        Ok(api_crate.krate.description)
    }

    /// Licenses of the versions in `index` that have none stored. Versions
    /// that could not be fetched are left out.
    async fn fetch_missing_licenses(
        &self,
        name: &OriginalName,
        index: &[IndexMetadata],
    ) -> HashMap<String, String> {
        let stored = match self
            .db
            .get_cratesio_licensed_versions(&name.to_canonical())
            .await
        {
            Ok(stored) => stored,
            Err(e) => {
                error!("Could not get the stored licenses of {name}: {e}");
                return HashMap::new();
            }
        };
        let missing: Vec<&str> = index
            .iter()
            .map(|m| m.vers.as_str())
            .filter(|vers| !stored.contains(*vers))
            .collect();

        let mut licenses = HashMap::with_capacity(missing.len());
        for nums in missing.chunks(self.licenses_per_request) {
            match self.fetch_licenses(name, nums).await {
                Ok(fetched) => licenses.extend(fetched),
                Err(e) => {
                    warn!("Could not fetch the licenses of {name} from crates.io: {e}");
                    break;
                }
            }
        }
        licenses
    }

    /// Licenses of the versions `nums`, at most `licenses_per_request`.
    async fn fetch_licenses(
        &self,
        name: &OriginalName,
        nums: &[&str],
    ) -> Result<HashMap<String, String>, String> {
        #[derive(Deserialize)]
        struct ApiVersions {
            versions: Vec<ApiVersion>,
        }

        let mut url = self.api_endpoint(&format!("{name}/versions"))?;
        url.query_pairs_mut()
            .extend_pairs(nums.iter().map(|num| ("nums[]", *num)))
            .append_pair("per_page", &self.licenses_per_request.to_string());
        let api_versions: ApiVersions = self
            .get_json(&format!("licenses of {name}"), || {
                self.client.get(url.clone())
            })
            .await?;
        Ok(api_versions
            .versions
            .into_iter()
            .map(ApiVersion::into_license)
            .collect())
    }

    async fn fetch_license(
        &self,
        name: &OriginalName,
        version: &Version,
    ) -> Result<String, String> {
        #[derive(Deserialize)]
        struct ApiVersionOf {
            version: ApiVersion,
        }

        let url = self.api_endpoint(&format!("{name}/{version}"))?;
        let api_version: ApiVersionOf = self
            .get_json(&format!("license of {name}@{version}"), || {
                self.client.get(url.clone())
            })
            .await?;
        Ok(api_version.version.into_license().1)
    }

    /// URL of `path` below `proxy.api`.
    fn api_endpoint(&self, path: &str) -> Result<Url, String> {
        match &self.api_url {
            Ok(api_url) => Ok(api_url.join(path)),
            Err(e) => Err(format!("proxy.api {e}")),
        }
    }

    /// Sends the request with retries and parses the JSON of a successful
    /// response.
    async fn get_json<T: DeserializeOwned>(
        &self,
        what: &str,
        request: impl Fn() -> RequestBuilder,
    ) -> Result<T, String> {
        let response = send_with_retries(what, self.retry_base_delay, request)
            .await
            .and_then(Response::error_for_status)
            .map_err(|e| e.to_string())?;
        response.json::<T>().await.map_err(|e| e.to_string())
    }
}

#[derive(Deserialize)]
struct ApiVersion {
    num: String,
    license: Option<String>,
}

impl ApiVersion {
    /// The version and its license, `UNKNOWN_LICENSE` if it declares none.
    fn into_license(self) -> (String, String) {
        let license = self
            .license
            .filter(|l| !l.trim().is_empty())
            .unwrap_or_else(|| UNKNOWN_LICENSE.to_string());
        (self.num, license)
    }
}

/// Sends the request built by `request` and retries it with a backoff on
/// transport errors, 429 and server errors. The first wait is `base_delay`.
/// Returns the last result.
async fn send_with_retries(
    what: &str,
    base_delay: Duration,
    request: impl Fn() -> RequestBuilder,
) -> reqwest::Result<Response> {
    let mut delay = base_delay;
    let mut tries = 1;
    loop {
        let result = request().send().await;
        let (retry_after, reason) = match &result {
            Ok(r) if is_retryable(r.status()) => (retry_after(r), r.status().to_string()),
            Err(e) if !e.is_builder() => (None, e.to_string()),
            _ => return result,
        };
        if tries >= MAX_TRIES {
            return result;
        }
        warn!("Try {tries}/{MAX_TRIES} to fetch {what} from crates.io failed: {reason}");
        tokio::time::sleep(retry_after.unwrap_or(delay).min(MAX_RETRY_DELAY)).await;
        delay *= 2;
        tries += 1;
    }
}

fn is_retryable(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// The wait requested with a `Retry-After` header in seconds.
fn retry_after(response: &Response) -> Option<Duration> {
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
        .map(Duration::from_secs)
}

#[derive(Default)]
struct CrateInfo {
    description: Option<String>,
    /// License per version, `UNKNOWN_LICENSE` if the version declares none.
    licenses: HashMap<String, String>,
}

fn parse_index(name: &OriginalName, data: &str) -> Option<Vec<IndexMetadata>> {
    match data
        .lines()
        .map(serde_json::from_str::<IndexMetadata>)
        .collect()
    {
        Ok(metadata) => Some(metadata),
        Err(e) => {
            error!("Could not parse prefetch data from crates.io for {name}: {e}");
            None
        }
    }
}

/// Path of a crate in the sparse index.
pub fn crate_sub_path(name: &OriginalName) -> String {
    // The index of crates.io uses the lowercase name with its separators
    let name = name.to_lowercase();
    match name.len() {
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => {
            let first_char = &name[0..1];
            format!("3/{first_char}/{name}")
        }
        _ => {
            let first_two = &name[0..2];
            let second_two = &name[2..4];
            format!("{first_two}/{second_two}/{name}")
        }
    }
}

#[cfg(test)]
mod tests;
