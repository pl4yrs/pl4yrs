use crate::config::BackendConfig;
use crate::services::updater::ReleaseChannel;
use pl4yrs_api::system::{
    SettingSource, SettingsPatch, SystemSettings, UpdateChannel, UpdateMode, UpdateSettings,
};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

pub const DEFAULT_RUNTIME_CONFIG: &str = "/etc/pl4yrs/backend.d/runtime.toml";
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("channel is pinned by a CLI or environment override")]
    Pinned,
    #[error("idle reboot interval must be between 1 and 1440 minutes")]
    InvalidInterval,
    #[error("invalid runtime configuration: {0}")]
    InvalidConfig(String),
    #[error("unable to persist settings: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone)]
pub struct SettingsService {
    inner: Arc<SettingsInner>,
}

struct SettingsInner {
    path: PathBuf,
    base: RuntimeUpdate,
    pinned_channel: Option<UpdateChannel>,
    write_lock: Mutex<()>,
    tx: watch::Sender<SystemSettings>,
}

#[derive(Default, serde::Deserialize)]
struct RuntimeConfig {
    #[serde(default)]
    update: RuntimeUpdate,
}

#[derive(Clone, Copy, Default, serde::Deserialize)]
struct RuntimeUpdate {
    channel: Option<UpdateChannel>,
    mode: Option<UpdateMode>,
    idle_reboot_minutes: Option<u16>,
}

impl SettingsService {
    pub fn new(path: PathBuf, base: &BackendConfig, pinned: Option<ReleaseChannel>) -> Self {
        let base = RuntimeUpdate {
            channel: base.update.channel.map(Into::into),
            mode: base.update.mode,
            idle_reboot_minutes: base.update.idle_reboot_minutes,
        };
        let pinned_channel = pinned.map(Into::into);
        let settings = match read_runtime(&path) {
            Ok((_, runtime)) => resolve(base, pinned_channel, runtime),
            Err(error) => {
                let mut settings = resolve(base, pinned_channel, RuntimeUpdate::default());
                settings.update.mode = UpdateMode::Manual;
                settings.config_error = Some(error.to_string());
                settings
            }
        };
        let (tx, _) = watch::channel(settings);
        Self {
            inner: Arc::new(SettingsInner {
                path,
                base,
                pinned_channel,
                write_lock: Mutex::new(()),
                tx,
            }),
        }
    }

    pub fn snapshot(&self) -> SystemSettings {
        self.inner.tx.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<SystemSettings> {
        self.inner.tx.subscribe()
    }

    pub fn patch(&self, patch: SettingsPatch) -> Result<SystemSettings, SettingsError> {
        let _guard = self
            .inner
            .write_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if patch.update.channel.is_some() && self.inner.pinned_channel.is_some() {
            return Err(SettingsError::Pinned);
        }
        if let Some(minutes) = patch.update.idle_reboot_minutes {
            validate_interval(minutes)?;
        }
        let (mut raw, _) = read_runtime(&self.inner.path)?;
        let update = raw
            .entry("update")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let update = update
            .as_table_mut()
            .ok_or_else(|| SettingsError::InvalidConfig("update must be a table".into()))?;
        if let Some(channel) = patch.update.channel {
            update.insert(
                "channel".into(),
                toml::Value::String(
                    match channel {
                        UpdateChannel::Stable => "stable",
                        UpdateChannel::Prerelease => "prerelease",
                    }
                    .into(),
                ),
            );
        }
        if let Some(mode) = patch.update.mode {
            update.insert(
                "mode".into(),
                toml::Value::String(
                    match mode {
                        UpdateMode::Manual => "manual",
                        UpdateMode::Automatic => "automatic",
                    }
                    .into(),
                ),
            );
        }
        if let Some(minutes) = patch.update.idle_reboot_minutes {
            update.insert(
                "idle_reboot_minutes".into(),
                toml::Value::Integer(minutes.into()),
            );
        }
        let text =
            toml::to_string(&raw).map_err(|e| SettingsError::InvalidConfig(e.to_string()))?;
        let runtime: RuntimeConfig =
            toml::from_str(&text).map_err(|e| SettingsError::InvalidConfig(e.to_string()))?;
        atomic_write(&self.inner.path, text.as_bytes())?;
        let snapshot = resolve(self.inner.base, self.inner.pinned_channel, runtime.update);
        self.inner.tx.send_replace(snapshot.clone());
        Ok(snapshot)
    }
}

fn read_runtime(path: &Path) -> Result<(toml::Table, RuntimeUpdate), SettingsError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let raw: toml::Table =
        toml::from_str(&text).map_err(|e| SettingsError::InvalidConfig(e.to_string()))?;
    let config: RuntimeConfig =
        toml::from_str(&text).map_err(|e| SettingsError::InvalidConfig(e.to_string()))?;
    if let Some(minutes) = config.update.idle_reboot_minutes {
        validate_interval(minutes)?;
    }
    Ok((raw, config.update))
}

fn validate_interval(minutes: u16) -> Result<(), SettingsError> {
    if (1..=1440).contains(&minutes) {
        Ok(())
    } else {
        Err(SettingsError::InvalidInterval)
    }
}

fn resolve(
    base: RuntimeUpdate,
    pinned: Option<UpdateChannel>,
    runtime: RuntimeUpdate,
) -> SystemSettings {
    SystemSettings {
        update: UpdateSettings {
            channel: pinned
                .or(runtime.channel)
                .or(base.channel)
                .unwrap_or_default(),
            mode: runtime.mode.or(base.mode).unwrap_or_default(),
            idle_reboot_minutes: runtime
                .idle_reboot_minutes
                .or(base.idle_reboot_minutes)
                .unwrap_or(30),
        },
        channel_source: if pinned.is_some() {
            SettingSource::Override
        } else if runtime.channel.is_some() {
            SettingSource::Runtime
        } else if base.channel.is_some() {
            SettingSource::Config
        } else {
            SettingSource::Default
        },
        saved_channel: runtime.channel,
        config_error: None,
    }
}

pub fn atomic_write(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("missing parent directory"))?;
    let tmp = parent.join(format!(
        ".pl4yrs-{}-{}.tmp",
        std::process::id(),
        TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    let result = (|| {
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        File::open(parent)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

impl From<ReleaseChannel> for UpdateChannel {
    fn from(value: ReleaseChannel) -> Self {
        match value {
            ReleaseChannel::Stable => Self::Stable,
            ReleaseChannel::Prerelease => Self::Prerelease,
        }
    }
}

impl From<UpdateChannel> for ReleaseChannel {
    fn from(value: UpdateChannel) -> Self {
        match value {
            UpdateChannel::Stable => Self::Stable,
            UpdateChannel::Prerelease => Self::Prerelease,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pl4yrs_api::system::UpdateSettingsPatch;

    #[test]
    fn base_automation_defaults_can_be_overridden_and_corrupt_runtime_fails_safe() {
        let dir = tempfile::tempdir().unwrap();
        let base_path = dir.path().join("backend.toml");
        fs::write(
            &base_path,
            "[update]\nchannel='prerelease'\nmode='automatic'\nidle_reboot_minutes=15\n",
        )
        .unwrap();
        let base = BackendConfig::load(&base_path);
        let path = dir.path().join("runtime.toml");
        let service = SettingsService::new(path.clone(), &base, None);
        assert_eq!(service.snapshot().update.mode, UpdateMode::Automatic);
        assert_eq!(service.snapshot().update.idle_reboot_minutes, 15);
        assert_eq!(service.snapshot().channel_source, SettingSource::Config);
        service
            .patch(SettingsPatch {
                update: UpdateSettingsPatch {
                    mode: Some(UpdateMode::Manual),
                    idle_reboot_minutes: Some(30),
                    ..Default::default()
                },
            })
            .unwrap();
        let reloaded = SettingsService::new(path.clone(), &base, None);
        assert_eq!(reloaded.snapshot().update.mode, UpdateMode::Manual);
        assert_eq!(reloaded.snapshot().update.idle_reboot_minutes, 30);
        fs::write(&path, "malformed {{").unwrap();
        let corrupt = SettingsService::new(path, &base, None).snapshot();
        assert_eq!(corrupt.update.mode, UpdateMode::Manual);
        assert!(corrupt.config_error.is_some());
    }

    fn patch(channel: UpdateChannel) -> SettingsPatch {
        SettingsPatch {
            update: UpdateSettingsPatch {
                channel: Some(channel),
                ..Default::default()
            },
        }
    }

    #[test]
    fn runtime_is_persisted_and_overrides_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.toml");
        let service = SettingsService::new(path.clone(), &BackendConfig::default(), None);
        assert_eq!(service.snapshot().update, UpdateSettings::default());
        let snapshot = service.patch(patch(UpdateChannel::Prerelease)).unwrap();
        assert_eq!(snapshot.channel_source, SettingSource::Runtime);
        assert_eq!(
            SettingsService::new(path, &BackendConfig::default(), None).snapshot(),
            snapshot
        );
    }

    #[test]
    fn pinned_channel_rejects_mutation_without_changing_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.toml");
        let service = SettingsService::new(
            path.clone(),
            &BackendConfig::default(),
            Some(ReleaseChannel::Stable),
        );
        assert!(matches!(
            service.patch(patch(UpdateChannel::Prerelease)),
            Err(SettingsError::Pinned)
        ));
        assert!(!path.exists());
        assert_eq!(service.snapshot().channel_source, SettingSource::Override);
    }

    #[test]
    fn unknown_fields_survive_and_invalid_runtime_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.toml");
        fs::write(&path, "future = 42\n[update]\nfuture_flag = true\n").unwrap();
        let service = SettingsService::new(path.clone(), &BackendConfig::default(), None);
        service.patch(patch(UpdateChannel::Prerelease)).unwrap();
        let raw: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["future"].as_integer(), Some(42));
        assert_eq!(raw["update"]["future_flag"].as_bool(), Some(true));
        fs::write(&path, "malformed {{").unwrap();
        assert!(service.patch(patch(UpdateChannel::Stable)).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "malformed {{");
    }

    #[test]
    fn invalid_interval_and_persistence_failure_do_not_publish() {
        let dir = tempfile::tempdir().unwrap();
        let service = SettingsService::new(
            dir.path().join("missing/runtime.toml"),
            &BackendConfig::default(),
            None,
        );
        let before = service.snapshot();
        assert!(service.patch(patch(UpdateChannel::Prerelease)).is_err());
        assert_eq!(service.snapshot(), before);
        let request = SettingsPatch {
            update: UpdateSettingsPatch {
                idle_reboot_minutes: Some(0),
                ..Default::default()
            },
        };
        assert!(matches!(
            service.patch(request),
            Err(SettingsError::InvalidInterval)
        ));
    }

    #[test]
    fn malformed_startup_config_falls_back_to_manual_with_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.toml");
        fs::write(&path, "[update]\nmode='automatic'\nidle_reboot_minutes=0").unwrap();
        let service = SettingsService::new(path, &BackendConfig::default(), None);
        assert_eq!(service.snapshot().update.mode, UpdateMode::Manual);
        assert!(service.snapshot().config_error.is_some());
    }
}
