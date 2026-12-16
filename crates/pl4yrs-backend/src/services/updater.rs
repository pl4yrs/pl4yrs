use anyhow::{Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;
use tracing::{debug, info, warn};

pub const DEFAULT_UPDATE_REPO: &str = "pl4yrs/pl4yrs-os";
pub const DEFAULT_BUILD_INFO_PATH: &str = "/etc/rugix/system-build-info.json";
pub const DEFAULT_INTERVAL_SECS: u64 = 3600;
pub const DEFAULT_INITIAL_DELAY_SECS: u64 = 120;
/// Random jitter added to the interval, so devices do not poll in lockstep.
const MAX_JITTER_SECS: u64 = 900;

const GITHUB_API: &str = "https://api.github.com";

/// Which releases the update checker considers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReleaseChannel {
    /// Only full releases; GitHub prereleases are ignored.
    Stable,
    /// Include development prereleases.
    Prerelease,
}

impl fmt::Display for ReleaseChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Stable => "stable",
            Self::Prerelease => "prerelease",
        })
    }
}

#[derive(Clone)]
pub struct UpdaterService {
    repo: String,
    build_info_path: PathBuf,
    channel: ReleaseChannel,
    settings: Option<super::settings::SettingsService>,
    updates: Option<super::updates::UpdateService>,
    interval: Duration,
    initial_delay: Duration,
}

/// Outcome of comparing the running version with the latest published one.
#[derive(Debug, PartialEq)]
pub enum UpdateCheck {
    Available {
        running: String,
        latest: String,
    },
    UpToDate,
    /// The published tag is not valid semver — nothing sensible to compare.
    Incomparable,
}

#[derive(Debug, Deserialize)]
struct SystemBuildInfo {
    release: ReleaseInfo,
}

#[derive(Debug, Deserialize)]
struct ReleaseInfo {
    version: String,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
}

impl UpdaterService {
    pub fn new(
        repo: String,
        build_info_path: PathBuf,
        channel: ReleaseChannel,
        interval: Duration,
        initial_delay: Duration,
    ) -> Self {
        Self {
            repo,
            build_info_path,
            channel,
            settings: None,
            updates: None,
            interval,
            initial_delay,
        }
    }

    pub fn with_updates(mut self, updates: super::updates::UpdateService) -> Self {
        self.updates = Some(updates);
        self
    }

    pub fn with_settings(mut self, settings: super::settings::SettingsService) -> Self {
        self.settings = Some(settings);
        self
    }

    /// Start the background polling task. Runs forever; logs and retries on failure.
    pub fn start_polling(&self) {
        let service = self.clone();
        let mut settings_rx = self.settings.as_ref().map(|settings| settings.subscribe());
        tokio::spawn(async move {
            tokio::time::sleep(service.initial_delay).await;
            let mut last_available: Option<String> = None;
            let mut last_failure: Option<String> = None;
            loop {
                match service.check_once().await {
                    Ok(UpdateCheck::Available { running, latest }) => {
                        if last_available.as_deref() != Some(latest.as_str()) {
                            info!(
                                running = %running,
                                available = %latest,
                                "system update available"
                            );
                            last_available = Some(latest);
                        }
                        last_failure = None;
                    }
                    Ok(UpdateCheck::UpToDate) => {
                        debug!("system is up to date");
                        if last_available.take().is_some() {
                            info!("system is up to date");
                        }
                        last_failure = None;
                    }
                    Ok(UpdateCheck::Incomparable) => {
                        debug!("latest release tag is not semver, skipping comparison");
                        last_failure = None;
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        if last_failure.as_deref() != Some(msg.as_str()) {
                            warn!("update check failed: {msg}");
                            last_failure = Some(msg);
                        }
                    }
                }
                let wait = tokio::time::sleep(service.interval + jitter(MAX_JITTER_SECS));
                if let Some(rx) = settings_rx.as_mut() {
                    tokio::select! {
                        _ = wait => {},
                        result = rx.changed() => { if result.is_err() { break; } },
                    }
                } else {
                    wait.await;
                }
            }
        });
    }

    async fn check_once(&self) -> Result<UpdateCheck> {
        if let Some(updates) = &self.updates {
            updates.check().await?;
            let snapshot = updates.snapshot();
            return Ok(match (snapshot.running_version, snapshot.candidate) {
                (Some(running), Some(candidate)) => UpdateCheck::Available {
                    running,
                    latest: candidate.version,
                },
                _ => UpdateCheck::UpToDate,
            });
        }
        let running = running_version(&self.build_info_path)?;
        let channel = self
            .settings
            .as_ref()
            .map(|settings| settings.snapshot().update.channel.into())
            .unwrap_or(self.channel);
        let tag = fetch_latest_release_tag(&self.repo, channel).await?;
        Ok(evaluate(&running, &tag))
    }
}

/// Compare versions per semver rules.
pub fn evaluate(running: &str, latest_tag: &str) -> UpdateCheck {
    let latest_str = latest_tag.strip_prefix('v').unwrap_or(latest_tag);
    let Ok(latest) = semver::Version::parse(latest_str) else {
        return UpdateCheck::Incomparable;
    };
    let running_str = running.strip_prefix('v').unwrap_or(running);
    match semver::Version::parse(running_str) {
        Ok(running_version) if latest > running_version => UpdateCheck::Available {
            running: running.to_owned(),
            latest: latest_str.to_owned(),
        },
        Ok(_) => UpdateCheck::UpToDate,
        Err(_) => UpdateCheck::Available {
            running: running.to_owned(),
            latest: latest_str.to_owned(),
        },
    }
}

fn running_version(path: &PathBuf) -> Result<String> {
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("unable to read {}", path.display()))?;
    let info: SystemBuildInfo = serde_json::from_str(&contents)
        .with_context(|| format!("unable to parse {}", path.display()))?;
    Ok(info.release.version)
}

async fn fetch_latest_release_tag(repo: &str, channel: ReleaseChannel) -> Result<String> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("pl4yrs-backend/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let tag = match channel {
        ReleaseChannel::Stable => fetch_stable_tag(&client, repo).await?,
        ReleaseChannel::Prerelease => fetch_newest_tag(&client, repo).await?,
    };
    tag.with_context(|| format!("no release found on the {channel} channel"))
}

/// The stable channel maps exactly onto GitHub's "latest release" concept,
/// which excludes prereleases and drafts server-side.
async fn fetch_stable_tag(client: &reqwest::Client, repo: &str) -> Result<Option<String>> {
    let url = format!("{GITHUB_API}/repos/{repo}/releases/latest");
    let resp = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("unable to fetch releases for {repo}"))?;
    // 404 means the repo has no full release yet. Don't treat it as an error.
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let release: GithubRelease = resp
        .error_for_status()
        .with_context(|| format!("release query for {repo} returned an error"))?
        .json()
        .await
        .context("unable to parse releases response")?;
    Ok(Some(release.tag_name))
}

/// The prerelease channel takes the newest non-draft release, prereleases included.
/// The list endpoint has no server-side filtering, so drafts are excluded here.
async fn fetch_newest_tag(client: &reqwest::Client, repo: &str) -> Result<Option<String>> {
    let url = format!("{GITHUB_API}/repos/{repo}/releases?per_page=20");
    let releases: Vec<GithubRelease> = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("unable to fetch releases for {repo}"))?
        .error_for_status()
        .with_context(|| format!("release query for {repo} returned an error"))?
        .json()
        .await
        .context("unable to parse releases response")?;
    Ok(select_release(releases))
}

/// Releases arrive newest-first; the first non-draft is the target.
fn select_release(releases: Vec<GithubRelease>) -> Option<String> {
    releases
        .into_iter()
        .filter(|r| !r.draft)
        .map(|r| r.tag_name)
        .next()
}

/// Cheap jitter derived from the clock — good enough to spread polls.
fn jitter(max_secs: u64) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    Duration::from_secs(nanos % (max_secs + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_same_release_is_up_to_date() {
        assert_eq!(evaluate("0.0.1", "v0.0.1"), UpdateCheck::UpToDate);
        assert_eq!(evaluate("0.0.1", "0.0.1"), UpdateCheck::UpToDate);
    }

    #[test]
    fn newer_release_is_available() {
        assert_eq!(
            evaluate("0.0.1", "v0.0.2"),
            UpdateCheck::Available {
                running: "0.0.1".into(),
                latest: "0.0.2".into(),
            }
        );
    }

    #[test]
    fn release_supersedes_its_own_dev_builds() {
        // 0.0.1-dev.X is a prerelease of 0.0.1, so the release is newer.
        assert_eq!(
            evaluate("0.0.1-dev.202611291045+g057f97b", "v0.0.1"),
            UpdateCheck::Available {
                running: "0.0.1-dev.202611291045+g057f97b".into(),
                latest: "0.0.1".into(),
            }
        );
    }

    #[test]
    fn post_release_dev_builds_update_the_release() {
        // Dev builds after v0.0.1 are 0.0.2-dev.X.
        assert_eq!(
            evaluate("0.0.1", "v0.0.2-dev.202611291500+gccccccc"),
            UpdateCheck::Available {
                running: "0.0.1".into(),
                latest: "0.0.2-dev.202611291500+gccccccc".into(),
            }
        );
    }

    #[test]
    fn dev_builds_order_by_timestamp() {
        assert_eq!(
            evaluate(
                "0.0.1-dev.202611291045+gaaaaaaa",
                "v0.0.1-dev.202611301230+gbbbbbbb"
            ),
            UpdateCheck::Available {
                running: "0.0.1-dev.202611291045+gaaaaaaa".into(),
                latest: "0.0.1-dev.202611301230+gbbbbbbb".into(),
            }
        );
        assert_eq!(
            evaluate(
                "0.0.1-dev.202611301230+gbbbbbbb",
                "v0.0.1-dev.202611291045+gaaaaaaa"
            ),
            UpdateCheck::UpToDate
        );
    }

    #[test]
    fn running_release_is_not_updated_to_dev_prerelease() {
        assert_eq!(
            evaluate("0.0.1", "v0.0.1-dev.202611291045+gaaaaaaa"),
            UpdateCheck::UpToDate
        );
    }

    #[test]
    fn legacy_epoch_version_is_always_outdated() {
        assert_eq!(
            evaluate("19700101000000", "v0.0.1"),
            UpdateCheck::Available {
                running: "19700101000000".into(),
                latest: "0.0.1".into(),
            }
        );
    }

    #[test]
    fn non_semver_tag_is_incomparable() {
        assert_eq!(evaluate("0.0.1", "nightly"), UpdateCheck::Incomparable);
        assert_eq!(evaluate("0.0.1", "v2026.11"), UpdateCheck::Incomparable);
    }

    #[test]
    fn parses_system_build_info() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("system-build-info.json");
        std::fs::write(
            &path,
            r#"{"name":"rpi-uboot-arm64-dev","release":{"id":"x@0.0.1","version":"0.0.1"}}"#,
        )
        .unwrap();
        assert_eq!(running_version(&path).unwrap(), "0.0.1");
    }

    #[test]
    fn running_version_errors_on_missing_file() {
        let path = PathBuf::from("/nonexistent/system-build-info.json");
        assert!(running_version(&path).is_err());
    }

    fn release(tag: &str, draft: bool, _prerelease: bool) -> GithubRelease {
        GithubRelease {
            tag_name: tag.into(),
            draft,
        }
    }

    #[test]
    fn parses_github_release_list() {
        let json = r#"[
            {"tag_name": "v0.0.2-dev.202611301200+gabc1234", "draft": true, "prerelease": true},
            {"tag_name": "v0.0.2-dev.202611301000+gdef5678", "draft": false, "prerelease": true}
        ]"#;
        let releases: Vec<GithubRelease> = serde_json::from_str(json).unwrap();
        assert_eq!(
            select_release(releases),
            Some("v0.0.2-dev.202611301000+gdef5678".into())
        );
    }

    #[test]
    fn select_release_takes_first_non_draft_regardless_of_prerelease_flag() {
        let releases = vec![
            release("v0.0.2-dev.202611291600+ghijkl", true, true),
            release("v0.0.2-dev.202611291500+gabc1234", false, true),
            release("v0.0.1", false, false),
        ];
        assert_eq!(
            select_release(releases),
            Some("v0.0.2-dev.202611291500+gabc1234".into())
        );
    }

    #[test]
    fn select_release_with_only_drafts_finds_nothing() {
        assert_eq!(select_release(vec![release("v0.0.2", true, false)]), None);
        assert_eq!(select_release(vec![]), None);
    }

    #[test]
    fn jitter_is_bounded() {
        for _ in 0..100 {
            assert!(jitter(MAX_JITTER_SECS) <= Duration::from_secs(MAX_JITTER_SECS));
        }
    }
}
