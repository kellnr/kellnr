use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use kellnr_http::metrics::{CONTENT_TYPE, ScrapeValues};
use kellnr_http::state::AppState;
use kellnr_http::token::strip_scheme;
use subtle::ConstantTimeEq;
use tracing::error;

/// Serves the Prometheus metrics. Only the metrics token opens the endpoint.
/// The route is not part of the generated API document.
pub(super) async fn metrics(axum::extract::State(state): AppState, headers: HeaderMap) -> Response {
    let Some(expected) = state.settings.metrics.required_token() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !is_bearer_token(&headers, expected) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response();
    }

    let db = match state.db.get_metrics_snapshot().await {
        Ok(snapshot) => snapshot,
        Err(e) => {
            error!("Failed to read the database values for the metrics: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    match state.metrics.render(&ScrapeValues {
        db,
        memory_cache_kellnr: state.crate_storage.cache_counts(),
        memory_cache_cratesio: state.cratesio_storage.cache_counts(),
        token_cache: state.token_cache.counts(),
    }) {
        Ok(body) => ([(header::CONTENT_TYPE, CONTENT_TYPE)], body).into_response(),
        Err(e) => {
            error!("Failed to encode the metrics: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn is_bearer_token(headers: &HeaderMap, expected: &str) -> bool {
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| strip_scheme(value, "Bearer"));
    provided.is_some_and(|token| bool::from(token.as_bytes().ct_eq(expected.as_bytes())))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use kellnr_db::test_utils::{TestCrateBuilder, test_drop_table};
    use kellnr_http::state::AppStateData;
    use kellnr_http::test_support::sqlite_test_state;
    use tower::ServiceExt;

    use super::*;
    use crate::routes::{create_router, nest_under_path_prefix};

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn with_metrics(state: AppStateData, enabled: bool) -> AppStateData {
        let mut settings = kellnr_settings::Settings::clone(&state.settings);
        settings.metrics.enabled = enabled;
        settings.metrics.token = Some(TOKEN.to_string());
        // The metrics token alone must open the endpoint, also when the
        // registry requires a login for everything else.
        settings.registry.auth_required = true;
        AppStateData {
            settings: Arc::new(settings),
            ..state
        }
    }

    async fn scrape(router: Router, authorization: Option<String>) -> Response {
        let mut request = Request::get("/metrics");
        if let Some(value) = authorization {
            request = request.header(header::AUTHORIZATION, value);
        }
        router
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn body_text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn metrics_need_the_metrics_token() {
        let rows = [
            ("disabled", false, Some(format!("Bearer {TOKEN}")), 404),
            ("no header", true, None, 401),
            ("wrong token", true, Some("Bearer wrong".to_string()), 401),
            ("no scheme", true, Some(TOKEN.to_string()), 401),
            ("basic scheme", true, Some(format!("Basic {TOKEN}")), 401),
            ("right token", true, Some(format!("Bearer {TOKEN}")), 200),
        ];
        let (state, _db) = sqlite_test_state().await;
        for (name, enabled, authorization, expected) in rows {
            let router = create_router(with_metrics(state.clone(), enabled), None);

            let response = scrape(router, authorization).await;

            assert_eq!(response.status().as_u16(), expected, "{name}");
            if expected == 401 {
                assert_eq!(
                    response.headers().get(header::WWW_AUTHENTICATE).unwrap(),
                    "Bearer",
                    "{name}"
                );
            }
        }
    }

    #[tokio::test]
    async fn scrape_reports_the_registry_totals() {
        let (state, db) = sqlite_test_state().await;
        TestCrateBuilder::new(&db)
            .name("metrics-crate")
            .build()
            .await
            .unwrap();
        let router = create_router(with_metrics(state, true), None);

        let response = scrape(router, Some(format!("Bearer {TOKEN}"))).await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            CONTENT_TYPE
        );
        let body = body_text(response).await;
        let lines: Vec<&str> = body.lines().collect();
        for expected in [
            "kellnr_crates{origin=\"kellnr\"} 1",
            "kellnr_crate_versions{origin=\"kellnr\"} 1",
            "kellnr_crates{origin=\"cratesio\"} 0",
            "kellnr_users 1",
        ] {
            assert!(lines.contains(&expected), "missing {expected}:\n{body}");
        }
    }

    #[tokio::test]
    async fn http_requests_are_counted_by_route_template() {
        let rows = [("at the root", ""), ("under a path prefix", "/registry")];
        for (name, path) in rows {
            let (state, _db) = sqlite_test_state().await;
            let mut state = with_metrics(state, true);
            let mut settings = kellnr_settings::Settings::clone(&state.settings);
            settings.origin.path = path.to_string();
            state.settings = Arc::new(settings);
            let prefix = state.settings.origin.path_prefix();
            let mut router = create_router(state, None);
            if !prefix.is_root() {
                router = nest_under_path_prefix(router, &prefix);
            }

            for (method, uri) in [
                (Method::GET, "/api/v1/health"),
                (Method::GET, "/"),
                (Method::GET, "/no/such/page"),
                (Method::from_bytes(b"BREW").unwrap(), "/api/v1/health"),
            ] {
                let request = Request::builder()
                    .method(method)
                    .uri(format!("{prefix}{uri}"))
                    .body(Body::empty())
                    .unwrap();
                router.clone().oneshot(request).await.unwrap();
            }
            let response = router
                .oneshot(
                    Request::get(format!("{prefix}/metrics"))
                        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let body = body_text(response).await;

            let lines: Vec<&str> = body.lines().collect();
            for expected in [
                r#"kellnr_http_requests_total{route="/api/v1/health",method="GET",status="200"} 1"#,
                r#"kellnr_http_request_duration_seconds_count{route="/api/v1/health",method="GET"} 1"#,
            ] {
                assert!(
                    lines.contains(&expected),
                    "{name}: missing {expected}:\n{body}"
                );
            }
            assert!(
                body.contains(r#"route="other""#),
                "{name}: no other route:\n{body}"
            );
            assert!(
                body.contains(r#"route="/","#),
                "{name}: no root route:\n{body}"
            );
            assert!(
                body.contains(r#"method="other""#),
                "{name}: no other method:\n{body}"
            );
            for leaked in ["/no/such/page", "BREW"] {
                assert!(!body.contains(leaked), "{name}: {leaked} leaked:\n{body}");
            }
        }
    }

    #[tokio::test]
    async fn scrape_fails_when_the_database_fails() {
        let (state, db) = sqlite_test_state().await;
        test_drop_table(&db, "doc_queue").await.unwrap();
        let router = create_router(with_metrics(state, true), None);

        let response = scrape(router, Some(format!("Bearer {TOKEN}"))).await;

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
