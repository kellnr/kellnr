//! Check whether a newer Kellnr release is available.
//!
//! A background task asks the GitHub API for the latest release and keeps the
//! answer in memory. A failed check is only logged at debug level, as
//! instances without internet access fail every check.

use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use kellnr_common::version::Version;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::debug;
use utoipa::ToSchema;

/// Latest stable release of Kellnr, without drafts and pre-releases.
pub const LATEST_RELEASE_URL: &str = "https://api.github.com/repos/kellnr/kellnr/releases/latest";

pub const CHECK_INTERVAL: Duration = Duration::from_hours(24);

/// A release that is newer than the running Kellnr.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AvailableUpdate {
    pub version: Version,
    /// The release on the Kellnr changelog
    pub changelog_url: String,
}

/// The latest release known from the last successful check.
#[derive(Debug, Clone, Default)]
pub struct LatestRelease(Arc<RwLock<Option<Version>>>);

impl LatestRelease {
    /// Asks `url` for the latest release. If that fails, the release of the
    /// last successful check is kept.
    pub async fn refresh(&self, client: &Client, url: &str) {
        match fetch_latest(client, url).await {
            Ok(version) => {
                *self.0.write().unwrap_or_else(PoisonError::into_inner) = Some(version);
            }
            Err(e) => debug!("Could not check for a new Kellnr release at {url}: {e}"),
        }
    }

    /// The latest release if it is newer than `current`, ignoring build
    /// metadata. Pre-releases and versions that are no `SemVer` never get an
    /// update.
    pub fn update_for(&self, current: &str) -> Option<AvailableUpdate> {
        let current = Version::try_from(current).ok()?;
        let latest = self
            .0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        if current.is_prerelease()
            || latest.is_prerelease()
            || latest <= current
            || latest.eq_ignoring_build(&current)
        {
            return None;
        }
        let release = latest.to_string();
        let without_build = release.split_once('+').map_or(release.as_str(), |(v, _)| v);
        let changelog_url = format!(
            "https://kellnr.io/changelog#v{}",
            without_build.replace('.', "-")
        );
        Some(AvailableUpdate {
            version: latest,
            changelog_url,
        })
    }
}

async fn fetch_latest(client: &Client, url: &str) -> Result<Version, String> {
    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
    }

    let release: Release = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| format!("invalid answer: {e}"))?;
    let tag = &release.tag_name;
    Version::try_from(tag.strip_prefix('v').unwrap_or(tag))
        .map_err(|e| format!("invalid release tag {tag:?}: {e}"))
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;

    use super::*;
    use crate::test_support::TestServer;

    async fn github_answering(status: StatusCode, body: String) -> TestServer {
        TestServer::start(Router::new().route(
            "/releases/latest",
            get(move || async move { (status, body).into_response() }),
        ))
        .await
    }

    async fn refreshed(latest: &LatestRelease, server: &TestServer) {
        latest
            .refresh(&Client::new(), &server.url("/releases/latest"))
            .await;
    }

    async fn latest_release(tag: &str) -> LatestRelease {
        let body = format!(r#"{{"tag_name":"{tag}"}}"#);
        let server = github_answering(StatusCode::OK, body).await;
        let latest = LatestRelease::default();
        refreshed(&latest, &server).await;
        latest
    }

    #[tokio::test]
    async fn update_is_offered_only_for_a_newer_stable_release() {
        let rows = [
            ("newer release", "v7.7.0", "7.6.1", Some("7.7.0")),
            ("tag without v", "7.7.0", "7.6.1", Some("7.7.0")),
            ("same release", "v7.6.1", "7.6.1", None),
            (
                "same release with build metadata",
                "v7.6.1+linux",
                "7.6.1",
                None,
            ),
            ("older release", "v7.6.0", "7.6.1", None),
            ("running a pre-release", "v7.7.0", "0.0.0-unknown", None),
            ("latest is a pre-release", "v7.7.0-rc.1", "7.6.1", None),
            ("running version no semver", "v7.7.0", "dev", None),
            ("tag no semver", "nightly", "7.6.1", None),
        ];
        for (name, tag, current, expected) in rows {
            let update = latest_release(tag).await.update_for(current);

            let version = update.as_ref().map(|u| u.version.to_string());
            assert_eq!(version.as_deref(), expected, "{name}");
        }
    }

    #[tokio::test]
    async fn update_links_to_the_release_in_the_changelog() {
        let rows = [
            ("release", "v7.10.2"),
            ("release with build metadata", "v7.10.2+linux"),
        ];
        for (name, tag) in rows {
            let update = latest_release(tag).await.update_for("7.6.1").unwrap();

            let url = update.changelog_url;
            assert_eq!(url, "https://kellnr.io/changelog#v7-10-2", "{name}");
        }
    }

    #[tokio::test]
    async fn failed_check_keeps_the_last_known_release() {
        let rows = [
            (
                "error status",
                Some((StatusCode::FORBIDDEN, r#"{"tag_name":"v9.0.0"}"#)),
            ),
            ("invalid json", Some((StatusCode::OK, "not json"))),
            (
                "invalid tag",
                Some((StatusCode::OK, r#"{"tag_name":"nightly"}"#)),
            ),
            ("unreachable server", None),
        ];
        for (name, answer) in rows {
            let latest = latest_release("v7.7.0").await;

            match answer {
                Some((status, body)) => {
                    refreshed(&latest, &github_answering(status, body.to_string()).await).await;
                }
                // Nothing listens on port 1, a privileged port
                None => latest.refresh(&Client::new(), "http://127.0.0.1:1/").await,
            }

            let version = latest.update_for("7.6.1").map(|u| u.version.to_string());
            assert_eq!(version.as_deref(), Some("7.7.0"), "{name}");
        }
    }
}
