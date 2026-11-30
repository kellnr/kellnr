use std::fmt::Display;

use clap::ValueEnum;
use provcfg::{ClapArgs, Configurable};
use serde::{Deserialize, Deserializer, Serialize};
use utoipa::ToSchema;

/// Optional notice shown to every web UI user under the header.
#[derive(Debug, Deserialize, Serialize, Eq, PartialEq, Clone, Configurable, ClapArgs, ToSchema)]
#[serde(default)]
#[configurable(clap_prefix = "banner")]
pub struct Banner {
    /// Enable the banner
    pub enabled: bool,

    /// Optional title rendered above the message
    pub title: Option<String>,

    /// Markdown message body
    pub message: String,

    /// Visual severity and icon of the banner. Unset shows no icon
    #[arg(value_enum)]
    pub severity: Option<BannerSeverity>,

    /// Allow users to dismiss the banner in their browser
    pub dismissible: bool,
}

impl Default for Banner {
    fn default() -> Self {
        Self {
            enabled: false,
            title: None,
            message: String::new(),
            severity: None,
            dismissible: true,
        }
    }
}

impl Banner {
    /// Rejects an enabled banner without a message, which would show an
    /// empty notice.
    pub fn validate(&self) -> Result<(), String> {
        if self.enabled && self.message.trim().is_empty() {
            return Err("banner.message is empty, but banner.enabled is true".to_string());
        }
        Ok(())
    }

    /// The title, or `None` if it is unset or blank.
    pub fn display_title(&self) -> Option<&str> {
        self.title.as_deref().filter(|t| !t.trim().is_empty())
    }
}

/// Visual severity of a banner.
#[derive(Debug, PartialEq, Eq, Clone, Copy, ValueEnum, ToSchema)]
#[schema(rename_all = "lowercase")]
pub enum BannerSeverity {
    Info,
    Warning,
    Error,
    Success,
}

impl<'de> Deserialize<'de> for BannerSeverity {
    fn deserialize<D>(de: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match String::deserialize(de)?.to_lowercase().as_str() {
            "info" => Ok(Self::Info),
            "warning" => Ok(Self::Warning),
            "error" => Ok(Self::Error),
            "success" => Ok(Self::Success),
            other => Err(serde::de::Error::custom(format!(
                "unknown banner severity {other:?}; expected \"info\", \"warning\", \"error\", or \"success\""
            ))),
        }
    }
}

impl Serialize for BannerSeverity {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl Display for BannerSeverity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BannerSeverity::Info => write!(f, "info"),
            BannerSeverity::Warning => write!(f, "warning"),
            BannerSeverity::Error => write!(f, "error"),
            BannerSeverity::Success => write!(f, "success"),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Deserialize)]
    struct Settings {
        banner: Banner,
    }

    #[test]
    fn banner_severity_accepts_known_values_in_any_case_and_rejects_others() {
        let rows = [
            ("lowercase", "warning", Some(BannerSeverity::Warning)),
            ("uppercase", "ERROR", Some(BannerSeverity::Error)),
            ("mixed case", "Success", Some(BannerSeverity::Success)),
            ("unknown", "loud", None),
        ];

        for (name, input, expected) in rows {
            let toml = format!("[banner]\nseverity = \"{input}\"");
            let parsed = toml::from_str::<Settings>(&toml).map(|s| s.banner.severity);

            match expected {
                Some(severity) => assert_eq!(parsed.ok(), Some(Some(severity)), "row {name}"),
                None => assert!(parsed.is_err(), "row {name}"),
            }
        }
    }

    #[test]
    fn enabled_banner_needs_a_message() {
        let rows = [
            ("disabled without message", false, "", true),
            ("enabled with message", true, "Down at 02:00", true),
            ("enabled without message", true, "", false),
            ("enabled with blank message", true, "  \n", false),
        ];

        for (name, enabled, message, valid) in rows {
            let banner = Banner {
                enabled,
                message: message.to_string(),
                ..Banner::default()
            };

            assert_eq!(banner.validate().is_ok(), valid, "row {name}");
        }
    }
}
