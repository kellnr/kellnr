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

/// Visual severity of a banner.
#[derive(Debug, PartialEq, Eq, Clone, Copy, ValueEnum, Default, ToSchema)]
#[schema(rename_all = "lowercase")]
pub enum BannerSeverity {
    #[default]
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
    fn banner_defaults_to_disabled() {
        let banner = Banner::default();

        assert!(!banner.enabled);
        assert_eq!(banner.title, None);
        assert_eq!(banner.message, "");
        assert_eq!(banner.severity, None);
        assert!(banner.dismissible);
    }

    #[test]
    fn banner_deserializes_case_insensitive_severity() {
        let toml = r#"
            [banner]
            enabled = true
            title = "Maintenance"
            message = "Down at 02:00"
            severity = "WARNING"
            dismissible = false
        "#;

        let settings: Settings = toml::from_str(toml).unwrap();
        let banner = settings.banner;

        assert!(banner.enabled);
        assert_eq!(banner.title.as_deref(), Some("Maintenance"));
        assert_eq!(banner.message, "Down at 02:00");
        assert_eq!(banner.severity, Some(BannerSeverity::Warning));
        assert!(!banner.dismissible);
    }

    #[test]
    fn banner_without_severity_has_none() {
        let toml = r#"
            [banner]
            enabled = true
            message = "Down at 02:00"
        "#;

        let settings: Settings = toml::from_str(toml).unwrap();

        assert_eq!(settings.banner.severity, None);
    }

    #[test]
    fn banner_serializes_severity_lowercase() {
        let banner = Banner {
            enabled: true,
            severity: Some(BannerSeverity::Success),
            ..Banner::default()
        };

        assert!(
            toml::to_string(&banner)
                .unwrap()
                .contains("severity = \"success\"")
        );
    }

    #[test]
    fn banner_rejects_unknown_severity() {
        let toml = r#"
            [banner]
            severity = "loud"
        "#;

        assert!(toml::from_str::<Settings>(toml).is_err());
    }
}
