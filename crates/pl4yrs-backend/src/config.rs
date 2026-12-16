use crate::services::updater::ReleaseChannel;
use serde::Deserialize;
use std::path::Path;
use tracing::warn;

pub const DEFAULT_CONFIG_PATH: &str = "/etc/pl4yrs/backend.toml";

#[derive(Debug, Default, Deserialize)]
pub struct BackendConfig {
    #[serde(default)]
    pub update: UpdateConfig,
}

#[derive(Debug, Default, Deserialize)]
pub struct UpdateConfig {
    /// Default release channel for update checks.
    pub channel: Option<ReleaseChannel>,
    pub mode: Option<pl4yrs_api::system::UpdateMode>,
    pub idle_reboot_minutes: Option<u16>,
}

impl BackendConfig {
    pub fn load(path: &Path) -> Self {
        let contents = match std::fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(err) => {
                if err.kind() != std::io::ErrorKind::NotFound {
                    warn!(path = %path.display(), error = %err, "unable to read backend config, ignoring it");
                }
                return Self::default();
            }
        };
        match toml::from_str::<Self>(&contents) {
            Ok(config) => {
                if config
                    .update
                    .idle_reboot_minutes
                    .is_some_and(|minutes| !(1..=1440).contains(&minutes))
                {
                    warn!(path = %path.display(), "invalid idle reboot interval in backend config, ignoring it");
                    Self::default()
                } else {
                    config
                }
            }
            Err(err) => {
                warn!(path = %path.display(), error = %err, "unable to parse backend config, ignoring it");
                Self::default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_config(contents: &str) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), contents).unwrap();
        file
    }

    #[test]
    fn missing_file_yields_empty_config() {
        let config = BackendConfig::load(Path::new("/nonexistent/backend.toml"));
        assert!(config.update.channel.is_none());
    }

    #[test]
    fn parses_update_channel() {
        let file = write_config("[update]\nchannel = \"prerelease\"\n");
        let config = BackendConfig::load(file.path());
        assert_eq!(config.update.channel, Some(ReleaseChannel::Prerelease));
    }

    #[test]
    fn parses_stable_channel() {
        let file = write_config("[update]\nchannel = \"stable\"\n");
        let config = BackendConfig::load(file.path());
        assert_eq!(config.update.channel, Some(ReleaseChannel::Stable));
    }

    #[test]
    fn malformed_file_yields_empty_config() {
        let file = write_config("this is not toml {{{");
        let config = BackendConfig::load(file.path());
        assert!(config.update.channel.is_none());
    }

    #[test]
    fn unknown_keys_are_ignored() {
        let file = write_config("[update]\nchannel = \"stable\"\nfuture_key = 42\n");
        let config = BackendConfig::load(file.path());
        assert_eq!(config.update.channel, Some(ReleaseChannel::Stable));
    }
}
