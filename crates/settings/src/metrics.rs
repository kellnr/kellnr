use provcfg::{ClapArgs, Configurable};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

const MIN_TOKEN_CHARS: usize = 32;

/// Prometheus metrics endpoint (`/metrics`).
#[derive(
    Debug, Default, Deserialize, Serialize, Eq, PartialEq, Clone, Configurable, ClapArgs, ToSchema,
)]
#[serde(default)]
#[configurable(clap_prefix = "metrics")]
pub struct Metrics {
    /// Serve Prometheus metrics at `/metrics`
    pub enabled: bool,

    /// Token a scraper sends as bearer token (prefer `KELLNR_METRICS__TOKEN`)
    #[serde(skip_serializing, default)]
    #[configurable(secret)]
    pub token: Option<String>,
}

impl Metrics {
    /// Rejects an enabled endpoint without a token, with a short one or with one that has
    /// surrounding whitespace, which scrapers strip before they send it.
    /// The message never contains the token.
    pub fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        let token = self.token.as_deref().unwrap_or_default();
        if token.trim().is_empty() {
            return Err("metrics.token is not set, but metrics.enabled is true".to_string());
        }
        if token.trim() != token {
            return Err("metrics.token has leading or trailing whitespace".to_string());
        }
        let chars = token.chars().count();
        if chars < MIN_TOKEN_CHARS {
            return Err(format!(
                "metrics.token has {chars} characters, at least {MIN_TOKEN_CHARS} are required"
            ));
        }
        Ok(())
    }

    /// The token if the endpoint is enabled and a token is set.
    pub fn required_token(&self) -> Option<&str> {
        if !self.enabled {
            return None;
        }
        self.token.as_deref().filter(|t| !t.trim().is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enabled_metrics_need_a_valid_token() {
        let rows = [
            ("disabled without token", false, None, true),
            ("disabled with short token", false, Some("short"), true),
            ("enabled without token", true, None, false),
            ("enabled with blank token", true, Some("   "), false),
            (
                "enabled with 31 characters",
                true,
                Some(&"a".repeat(31)[..]),
                false,
            ),
            (
                "enabled with 32 characters",
                true,
                Some(&"a".repeat(32)[..]),
                true,
            ),
            (
                "enabled with trailing newline",
                true,
                Some(&format!("{}\n", "a".repeat(32))[..]),
                false,
            ),
            (
                "enabled with leading space",
                true,
                Some(&format!(" {}", "a".repeat(32))[..]),
                false,
            ),
        ];

        for (name, enabled, token, valid) in rows {
            let metrics = Metrics {
                enabled,
                token: token.map(str::to_string),
            };

            let result = metrics.validate();
            assert_eq!(result.is_ok(), valid, "row {name}");
            if let (Err(e), Some(t)) = (&result, token) {
                assert!(
                    !e.contains(t) || t.trim().is_empty(),
                    "row {name} leaks token"
                );
            }
        }
    }

    #[test]
    fn required_token_is_only_returned_for_an_enabled_endpoint() {
        let token = Some("t".repeat(32));
        let rows = [
            ("enabled with token", true, token.clone(), true),
            ("disabled with token", false, token, false),
            ("enabled without token", true, None, false),
            (
                "enabled with blank token",
                true,
                Some("   ".to_string()),
                false,
            ),
        ];

        for (name, enabled, token, open) in rows {
            let metrics = Metrics { enabled, token };
            assert_eq!(metrics.required_token().is_some(), open, "row {name}");
        }
    }
}
