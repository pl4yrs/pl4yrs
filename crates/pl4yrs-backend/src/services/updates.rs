use super::{
    sendspin::SendSpinService,
    settings::SettingsService,
    update_worker::{self, WorkerAction, WorkerRecord},
};
use anyhow::{Context, Result, bail};
use pl4yrs_api::{
    system::{UpdateChannel, UpdateMode},
    updates::{
        InstallUpdate, RebootRequest, UpdateCandidate, UpdateOperation, UpdateStage, UpdateStatus,
    },
};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, watch};

#[derive(Debug, Clone, Deserialize)]
struct BuildInfo {
    name: String,
    release: BuildRelease,
}

#[derive(Debug, Clone, Deserialize)]
struct BuildRelease {
    version: String,
}

#[derive(Debug, thiserror::Error)]
pub enum UpdateFailure {
    #[error("{0}")]
    Conflict(&'static str),
    #[error("update candidate is stale; check again")]
    StaleCandidate,
    #[error("update recovery is required; inspect the device before retrying")]
    RecoveryRequired,
    #[error("system management unavailable: {0}")]
    Unavailable(String),
    #[error("worker start could not be confirmed; refresh operation status: {0}")]
    WorkerFailure(String),
}

#[derive(Debug, Deserialize)]
struct Release {
    id: u64,
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
struct Asset {
    id: u64,
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Clone)]
struct Candidate {
    public: UpdateCandidate,
    release_id: u64,
    url: String,
    channel: UpdateChannel,
    system: String,
}

struct Inner {
    build: Option<BuildInfo>,
    candidate: Option<Candidate>,
    last_check: Option<Instant>,
    last_checked_channel: Option<UpdateChannel>,
    idle: IdleTimer,
    last_policy: Option<(UpdateMode, u16)>,
    last_idle_epoch: u64,
    auto_retry: AutoRetry,
    capability_check: Option<Instant>,
}

#[derive(Default)]
struct AutoRetry {
    candidate: Option<String>,
    failures: u32,
    next: Option<Instant>,
}

impl AutoRetry {
    fn ready(&mut self, candidate: &str, now: Instant) -> bool {
        if self.candidate.as_deref() != Some(candidate) {
            *self = Self {
                candidate: Some(candidate.to_owned()),
                ..Default::default()
            };
        }
        self.next.is_none_or(|next| now >= next)
    }

    fn failed(&mut self, now: Instant) -> Duration {
        let delay = Duration::from_secs((30u64 << self.failures.min(7)).min(3600));
        self.failures = self.failures.saturating_add(1);
        self.next = Some(now + delay);
        delay
    }
}

#[derive(Default)]
pub struct IdleTimer {
    since: Option<Instant>,
    receipt: Option<(String, u64)>,
}

impl IdleTimer {
    pub fn remaining(&mut self, now: Instant, idle: bool, duration: Duration) -> Option<Duration> {
        if !idle {
            self.since = None;
            return None;
        }
        let since = *self.since.get_or_insert(now);
        Some(duration.saturating_sub(now.saturating_duration_since(since)))
    }

    fn reset(&mut self) {
        self.since = None;
    }

    fn observe_receipt(&mut self, operation: &str, safety_failures: u64) {
        if self
            .receipt
            .as_ref()
            .is_none_or(|(id, failures)| id != operation || *failures != safety_failures)
        {
            self.reset();
            self.receipt = Some((operation.to_owned(), safety_failures));
        }
    }
}

#[derive(Clone)]
pub struct UpdateService {
    repo: String,
    build_path: PathBuf,
    pub state_dir: PathBuf,
    settings: SettingsService,
    player: SendSpinService,
    http: reqwest::Client,
    inner: Arc<Mutex<Inner>>,
    pub mutation: Arc<Mutex<()>>,
    check_lock: Arc<Mutex<()>>,
    tx: watch::Sender<UpdateStatus>,
    #[cfg(test)]
    fixture_dir: Option<PathBuf>,
}

impl UpdateService {
    pub fn new(
        repo: String,
        build_path: PathBuf,
        state_dir: PathBuf,
        settings: SettingsService,
        player: SendSpinService,
    ) -> Result<Self> {
        let parts: Vec<_> = repo.split('/').collect();
        if parts.len() != 2
            || parts.iter().any(|s| {
                s.is_empty()
                    || !s
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            })
        {
            bail!("invalid update repository");
        }
        let http = reqwest::Client::builder()
            .user_agent(concat!("pl4yrs-backend/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(20))
            .build()?;
        let (tx, _) = watch::channel(UpdateStatus::default());
        Ok(Self {
            repo,
            build_path,
            state_dir,
            settings,
            player,
            http,
            inner: Arc::new(Mutex::new(Inner {
                build: None,
                candidate: None,
                last_check: None,
                last_checked_channel: None,
                idle: IdleTimer::default(),
                last_policy: None,
                last_idle_epoch: 0,
                auto_retry: AutoRetry::default(),
                capability_check: None,
            })),
            mutation: Arc::new(Mutex::new(())),
            check_lock: Arc::new(Mutex::new(())),
            tx,
            #[cfg(test)]
            fixture_dir: None,
        })
    }

    pub fn snapshot(&self) -> UpdateStatus {
        self.tx.borrow().clone()
    }
    pub fn subscribe(&self) -> watch::Receiver<UpdateStatus> {
        self.tx.subscribe()
    }

    fn publish(&self, change: impl FnOnce(&mut UpdateStatus)) {
        self.tx.send_if_modified(|snapshot| {
            let before = snapshot.clone();
            change(snapshot);
            if *snapshot == before {
                false
            } else {
                snapshot.revision = snapshot.revision.wrapping_add(1);
                true
            }
        });
    }

    pub async fn check(&self) -> Result<()> {
        let Ok(_guard) = self.check_lock.try_lock() else {
            return Ok(());
        };
        let channel = self.settings.snapshot().update.channel;
        {
            let mut inner = self.inner.lock().await;
            let changed = inner
                .candidate
                .as_ref()
                .is_some_and(|candidate| candidate.channel != channel);
            if changed {
                inner.candidate = None;
                self.publish(|s| s.candidate = None);
            }
            if inner
                .last_check
                .is_some_and(|at| at.elapsed() < Duration::from_secs(30))
            {
                return Ok(());
            }
            inner.last_check = Some(Instant::now());
            inner.last_checked_channel = Some(channel);
        }
        self.publish(|s| {
            s.checking = true;
            s.check_error = None;
        });
        let result = self.discover(channel).await;
        let _mutation = self.mutation.lock().await;
        if channel != self.settings.snapshot().update.channel {
            self.inner.lock().await.candidate = None;
            self.publish(|s| {
                s.checking = false;
                s.candidate = None;
            });
            return Ok(());
        }
        match result {
            Ok((build, candidate)) => {
                let mut inner = self.inner.lock().await;
                self.publish(|s| {
                    s.checking = false;
                    s.system = Some(build.name.clone());
                    s.running_version = Some(build.release.version.clone());
                    s.candidate = candidate.as_ref().map(|c| c.public.clone());
                });
                inner.build = Some(build);
                inner.candidate = candidate;
                Ok(())
            }
            Err(error) => {
                self.inner.lock().await.candidate = None;
                self.publish(|s| {
                    s.checking = false;
                    s.candidate = None;
                    s.check_error = Some(format!("{error:#}"));
                });
                Err(error)
            }
        }
    }

    async fn discover(&self, channel: UpdateChannel) -> Result<(BuildInfo, Option<Candidate>)> {
        let build: BuildInfo = serde_json::from_slice(&tokio::fs::read(&self.build_path).await?)?;
        validate_system_name(&build.name)?;
        let mut releases = Vec::new();
        for page in 1..=5 {
            let response = self
                .http
                .get(format!(
                    "https://api.github.com/repos/{}/releases?per_page=100&page={page}",
                    self.repo
                ))
                .send()
                .await?
                .error_for_status()?;
            let bytes = metadata_body(response).await?;
            let batch: Vec<Release> = serde_json::from_slice(&bytes)?;
            let done = batch.len() < 100;
            releases.extend(batch);
            if done {
                break;
            }
        }
        let candidate = select_candidate(&releases, &build, channel, &self.repo)?;
        if candidate.is_none() && !system_assets_exist(&releases, &build.name) {
            bail!("no updates are published for system image {}", build.name);
        }
        Ok((build, candidate))
    }

    pub fn channel_change_allowed(&self) -> Result<()> {
        if let Some(record) = WorkerRecord::read(&self.state_dir)?
            && !matches!(
                record.operation.stage,
                UpdateStage::Completed | UpdateStage::Failed | UpdateStage::RolledBack
            )
        {
            bail!(if record.operation.stage == UpdateStage::RecoveryRequired {
                UpdateFailure::RecoveryRequired
            } else {
                UpdateFailure::Conflict("channel cannot change while an update is active or staged")
            });
        }
        Ok(())
    }

    pub async fn install(&self, request: InstallUpdate) -> Result<UpdateOperation> {
        if !request.confirm {
            bail!(UpdateFailure::Conflict(
                "installation requires explicit confirmation"
            ));
        }
        let _guard = self.mutation.lock().await;
        self.install_locked(&request.candidate_id, false, request.force)
            .await
    }

    async fn install_locked(
        &self,
        candidate_id: &str,
        automatic: bool,
        force: bool,
    ) -> Result<UpdateOperation> {
        self.channel_change_allowed()?;
        let idle_epoch = self.player.idle_epoch();
        if !automatic && !force && !self.player.is_fresh_idle() {
            bail!(UpdateFailure::Conflict(
                "playback is active or unknown; explicit override is required"
            ));
        }
        let candidate = self
            .inner
            .lock()
            .await
            .candidate
            .clone()
            .ok_or(UpdateFailure::Conflict("no eligible update is available"))?;
        if candidate.public.id != candidate_id
            || candidate.channel != self.settings.snapshot().update.channel
        {
            bail!(UpdateFailure::StaleCandidate);
        }
        let response = self
            .http
            .get(format!(
                "https://api.github.com/repos/{}/releases/{}",
                self.repo, candidate.release_id
            ))
            .send()
            .await?
            .error_for_status()?;
        let release: Release = serde_json::from_slice(&metadata_body(response).await?)?;
        let build: BuildInfo = serde_json::from_slice(&tokio::fs::read(&self.build_path).await?)?;
        revalidate_candidate(&candidate, release, &build, &self.repo)?;
        self.require_management().await?;
        let info = self.system_info().await?;
        let (active, spare) = update_worker::boot_groups(&info)?;
        let _disk_lock = update_worker::operation_lock(&self.state_dir)?;
        let id = format!(
            "{}-{}-{}",
            update_worker::unix_now(),
            std::process::id(),
            self.snapshot().revision
        );
        let record = WorkerRecord {
            operation: UpdateOperation {
                id,
                stage: UpdateStage::Installing,
                version: Some(candidate.public.version),
                progress: None,
                error: None,
                automatic,
            },
            system: Some(candidate.system),
            action: WorkerAction::Install { url: candidate.url },
            boot_id: self.current_boot_id().await?,
            origin_group: active,
            target_group: Some(spare),
            target_hashes: None,
            started_at: update_worker::unix_now(),
            finished: false,
            force,
            player_socket: self.player.socket_path(),
            reboot_safety_failures: 0,
            // Consent is bound to the idle epoch at confirmation time: any
            // playback interruption before or during staging invalidates it.
            reboot_consent_epoch: (!automatic && !force).then_some(idle_epoch),
        };
        record.save(&self.state_dir)?;
        drop(_disk_lock);
        self.dispatch(record).await
    }

    async fn dispatch(&self, record: WorkerRecord) -> Result<UpdateOperation> {
        self.dispatch_result(record, update_worker::start_worker().await)
            .await
    }

    async fn dispatch_result(
        &self,
        mut record: WorkerRecord,
        result: Result<()>,
    ) -> Result<UpdateOperation> {
        if let Err(error) = result {
            if let Ok(_disk_lock) = update_worker::operation_lock(&self.state_dir) {
                let latest = WorkerRecord::read(&self.state_dir)?
                    .context("operation disappeared during dispatch")?;
                if latest.operation.id == record.operation.id && !latest.finished {
                    record.operation.stage = UpdateStage::RecoveryRequired;
                    record.operation.error = Some(format!(
                        "worker start failed; reconcile before retrying: {error:#}"
                    ));
                    record.finished = true;
                    record.save(&self.state_dir)?;
                } else {
                    record = latest;
                }
                self.publish(|s| s.operation = Some(record.operation));
            }
            return Err(UpdateFailure::WorkerFailure(format!("{error:#}")).into());
        }
        self.publish(|s| s.operation = Some(record.operation.clone()));
        Ok(record.operation)
    }

    pub async fn reboot(&self, request: RebootRequest) -> Result<UpdateOperation> {
        if !request.confirm {
            bail!(UpdateFailure::Conflict(
                "reboot requires explicit confirmation"
            ));
        }
        let _guard = self.mutation.lock().await;
        self.reboot_locked(request.force).await
    }

    async fn reboot_locked(&self, force: bool) -> Result<UpdateOperation> {
        let idle_epoch = self.player.idle_epoch();
        if !force && !self.player.is_fresh_idle() {
            bail!(UpdateFailure::Conflict(
                "playback is active or unknown; explicit override is required"
            ));
        }
        let _disk_lock = update_worker::operation_lock(&self.state_dir)?;
        let previous = WorkerRecord::read(&self.state_dir)?;
        self.require_management().await?;
        let info = self.system_info().await?;
        let (active, _) = update_worker::boot_groups(&info)?;
        let mut record = if let Some(record) =
            previous.filter(|r| r.operation.stage == UpdateStage::RebootPending)
        {
            record
        } else {
            self.channel_change_allowed()?;
            WorkerRecord {
                operation: UpdateOperation {
                    id: format!(
                        "reboot-{}-{}",
                        update_worker::unix_now(),
                        self.snapshot().revision
                    ),
                    stage: UpdateStage::Rebooting,
                    version: None,
                    progress: None,
                    error: None,
                    automatic: false,
                },
                system: None,
                action: WorkerAction::Reboot,
                boot_id: String::new(),
                origin_group: active.clone(),
                target_group: None,
                target_hashes: None,
                started_at: 0,
                finished: false,
                force,
                player_socket: self.player.socket_path(),
                reboot_safety_failures: 0,
                reboot_consent_epoch: None,
            }
        };
        if record.origin_group != active {
            bail!(UpdateFailure::RecoveryRequired);
        }
        if !force && (!self.player.is_fresh_idle() || self.player.idle_epoch() != idle_epoch) {
            bail!(UpdateFailure::Conflict(
                "playback changed while preparing reboot; confirm again"
            ));
        }
        record.prepare_reboot(
            force,
            self.current_boot_id().await?,
            self.player.socket_path(),
        );
        // A confirmed non-force reboot is fresh consent at the current idle
        // epoch: a transient final-check deferral may retry while the epoch
        // is uninterrupted, but any playback interruption invalidates it.
        record.reboot_consent_epoch = (!force).then_some(idle_epoch);
        record.save(&self.state_dir)?;
        drop(_disk_lock);
        self.dispatch(record).await
    }

    pub fn start(&self) {
        let service = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                interval.tick().await;
                if let Err(error) = service.tick().await {
                    service.publish(|s| s.reboot_blocked_reason = Some(format!("{error:#}")));
                }
            }
        });
    }

    async fn refresh_capabilities(&self, force: bool) -> pl4yrs_api::updates::UpdateCapabilities {
        let mut inner = self.inner.lock().await;
        if !force
            && inner
                .capability_check
                .is_some_and(|at| at.elapsed() < Duration::from_secs(30))
        {
            return self.snapshot().capabilities;
        }
        inner.capability_check = Some(Instant::now());
        drop(inner);
        let capabilities = update_worker::management_capabilities().await;
        self.publish(|status| status.capabilities = capabilities.clone());
        capabilities
    }

    async fn require_management(&self) -> Result<()> {
        let capabilities = self.refresh_capabilities(true).await;
        if !capabilities.updates || !capabilities.reboot {
            bail!(UpdateFailure::Unavailable(
                capabilities
                    .reason
                    .unwrap_or_else(|| "secure Rugix daemon support is required".into())
            ));
        }
        Ok(())
    }

    async fn tick(&self) -> Result<()> {
        let Ok(_guard) = self.mutation.try_lock() else {
            return Ok(());
        };
        self.refresh_capabilities(false).await;
        let policy = self.settings.snapshot().update;
        {
            let mut inner = self.inner.lock().await;
            let channel_changed = inner
                .last_checked_channel
                .is_some_and(|channel| channel != policy.channel);
            if channel_changed {
                inner.candidate = None;
                self.publish(|s| s.candidate = None);
            }
            if channel_changed
                && !self.snapshot().checking
                && inner
                    .last_check
                    .is_none_or(|at| at.elapsed() >= Duration::from_secs(30))
            {
                let service = self.clone();
                tokio::spawn(async move {
                    let _ = service.check().await;
                });
            }
        }
        let mut record = WorkerRecord::read(&self.state_dir)?;
        if let Some(current) = record.as_mut() {
            self.reconcile(current).await?;
            self.publish(|s| s.operation = Some(current.operation.clone()));
        }
        let pending = record
            .as_ref()
            .filter(|r| r.operation.stage == UpdateStage::RebootPending);
        let mut inner = self.inner.lock().await;
        let idle_epoch = self.player.idle_epoch();
        if inner.last_idle_epoch != idle_epoch {
            inner.idle.reset();
            inner.last_idle_epoch = idle_epoch;
        }
        if inner.last_policy != Some((policy.mode, policy.idle_reboot_minutes)) {
            if inner.last_policy.map(|policy| policy.0) != Some(policy.mode) {
                inner.auto_retry = AutoRetry::default();
            }
            inner.idle.reset();
            inner.last_policy = Some((policy.mode, policy.idle_reboot_minutes));
        }
        if let Some(pending) = pending {
            inner
                .idle
                .observe_receipt(&pending.operation.id, pending.reboot_safety_failures);
            if !pending.operation.automatic {
                inner.idle.reset();
                let consent_valid = pending.manual_reboot_consent_valid(idle_epoch);
                drop(inner);
                if (self.player.is_fresh_idle() && consent_valid) || pending.force {
                    self.reboot_locked(pending.force).await?;
                } else {
                    self.publish(|s| {
                        s.reboot_blocked_reason = Some(if consent_valid {
                            "Playback is active or unknown; confirm reboot explicitly".into()
                        } else {
                            "Playback or player status changed after installation; confirm reboot explicitly".into()
                        })
                    });
                }
                return Ok(());
            }
            if policy.mode == UpdateMode::Automatic {
                let duration = Duration::from_secs(u64::from(policy.idle_reboot_minutes) * 60);
                let remaining =
                    inner
                        .idle
                        .remaining(Instant::now(), self.player.is_fresh_idle(), duration);
                self.publish(|s| {
                    s.idle_reboot_remaining_secs = remaining.map(|d| d.as_secs());
                    s.reboot_blocked_reason = if remaining.is_none() {
                        Some("Waiting for fresh idle player status".into())
                    } else {
                        None
                    };
                });
                drop(inner);
                if remaining.is_some_and(|d| d.is_zero()) && self.player.is_fresh_idle() {
                    self.reboot_locked(false).await?;
                }
                return Ok(());
            }
        }
        inner.idle.reset();
        let candidate = inner.candidate.clone();
        drop(inner);
        self.publish(|s| {
            s.idle_reboot_remaining_secs = None;
        });
        let eligible = record.as_ref().is_none_or(|r| {
            matches!(
                r.operation.stage,
                UpdateStage::Completed | UpdateStage::Failed | UpdateStage::RolledBack
            )
        });
        if policy.mode == UpdateMode::Automatic
            && eligible
            && let Some(candidate) = candidate.as_ref()
            && record.as_ref().and_then(|r| r.operation.version.as_ref())
                != Some(&candidate.public.version)
        {
            if !self
                .inner
                .lock()
                .await
                .auto_retry
                .ready(&candidate.public.id, Instant::now())
            {
                return Ok(());
            }
            if let Err(error) = self.install_locked(&candidate.public.id, true, false).await {
                self.inner.lock().await.auto_retry.failed(Instant::now());
                return Err(error);
            }
            self.inner.lock().await.auto_retry = AutoRetry::default();
        } else {
            self.publish(|s| s.reboot_blocked_reason = None);
        }
        Ok(())
    }

    async fn current_boot_id(&self) -> Result<String> {
        #[cfg(test)]
        if let Some(dir) = &self.fixture_dir {
            return Ok(tokio::fs::read_to_string(dir.join("boot-id"))
                .await?
                .trim()
                .into());
        }
        update_worker::boot_id().await
    }

    async fn system_info(&self) -> Result<serde_json::Value> {
        #[cfg(test)]
        if let Some(dir) = &self.fixture_dir {
            return Ok(serde_json::from_slice(
                &tokio::fs::read(dir.join("system.json")).await?,
            )?);
        }
        update_worker::query_system().await
    }

    async fn reconcile(&self, record: &mut WorkerRecord) -> Result<()> {
        let current_boot = self.current_boot_id().await?;
        if current_boot == record.boot_id {
            if record.operation.stage == UpdateStage::Rebooting
                && update_worker::unix_now().saturating_sub(record.started_at) > 120
                && let Ok(_disk_lock) = update_worker::operation_lock(&self.state_dir)
            {
                let latest =
                    WorkerRecord::read(&self.state_dir)?.context("reboot operation disappeared")?;
                if latest.operation.id == record.operation.id
                    && latest.operation.stage == UpdateStage::Rebooting
                {
                    record.operation.stage = UpdateStage::RecoveryRequired;
                    record.operation.error = Some(
                        "Reboot did not complete; inspect boot selection before trying again"
                            .into(),
                    );
                    record.finished = true;
                    record.save(&self.state_dir)?;
                } else {
                    *record = latest;
                }
            }
            if !record.finished
                && record.operation.stage == UpdateStage::Installing
                && update_worker::unix_now().saturating_sub(record.started_at) > 30
                && let Ok(_disk_lock) = update_worker::operation_lock(&self.state_dir)
            {
                let latest =
                    WorkerRecord::read(&self.state_dir)?.context("update operation disappeared")?;
                if latest.operation.id == record.operation.id && !latest.finished {
                    record.operation.stage = UpdateStage::RecoveryRequired;
                    record.operation.error = Some("Worker is no longer holding the operation lock; installation completion is uncertain".into());
                    record.finished = true;
                    record.save(&self.state_dir)?;
                } else {
                    *record = latest;
                }
            }
            return Ok(());
        }
        let _disk_lock = update_worker::operation_lock(&self.state_dir)?;
        let info = self.system_info().await?;
        let active = info["boot"]["activeGroup"]
            .as_str()
            .context("active group unavailable")?;
        let default = info["boot"]["defaultGroup"]
            .as_str()
            .context("default group unavailable")?;
        match record.operation.stage {
            UpdateStage::Installing | UpdateStage::RecoveryRequired => {
                record.operation.stage = UpdateStage::RecoveryRequired;
                record.operation.error =
                    Some("Device restarted without a confirmed installation result".into());
            }
            UpdateStage::Rebooting | UpdateStage::VerifyingBoot => {
                record.operation.stage = if record.target_group.is_none() {
                    UpdateStage::Completed
                } else if record.target_group.as_deref() == Some(active) {
                    if active == default {
                        UpdateStage::Completed
                    } else {
                        UpdateStage::VerifyingBoot
                    }
                } else {
                    UpdateStage::RolledBack
                };
                if record.operation.stage == UpdateStage::Completed {
                    let build: BuildInfo =
                        serde_json::from_slice(&tokio::fs::read(&self.build_path).await?)?;
                    if record
                        .operation
                        .version
                        .as_ref()
                        .is_some_and(|v| !same_version(v, &build.release.version))
                        || record
                            .system
                            .as_ref()
                            .is_some_and(|name| *name != build.name)
                        || record.target_group.as_ref().is_some_and(|target| {
                            record.target_hashes.is_none()
                                || record.target_hashes.as_ref()
                                    != slot_hashes_or_none(&info, target).as_ref()
                        })
                    {
                        record.operation.stage = UpdateStage::RecoveryRequired;
                        record.operation.error =
                            Some("Running version does not match requested update".into());
                    }
                }
            }
            UpdateStage::RebootPending => {
                if active == record.origin_group {
                    record.boot_id = current_boot.clone();
                } else if record.target_group.as_deref() == Some(active) {
                    record.operation.stage = UpdateStage::VerifyingBoot;
                } else {
                    record.operation.stage = UpdateStage::RecoveryRequired;
                }
                record.force = false;
                record.reboot_consent_epoch = None;
            }
            _ => {}
        }
        if matches!(
            record.operation.stage,
            UpdateStage::Completed | UpdateStage::RolledBack | UpdateStage::RecoveryRequired
        ) {
            record.boot_id = current_boot;
        }
        record.finished = true;
        record.save(&self.state_dir)?;
        Ok(())
    }
}

fn revalidate_candidate(
    candidate: &Candidate,
    release: Release,
    build: &BuildInfo,
    repo: &str,
) -> Result<()> {
    validate_system_name(&build.name)?;
    let fresh = select_candidate(&[release], build, candidate.channel, repo)
        .map_err(|error| error.context(UpdateFailure::StaleCandidate))?
        .ok_or(UpdateFailure::StaleCandidate)?;
    if fresh.public != candidate.public
        || fresh.url != candidate.url
        || fresh.system != candidate.system
    {
        bail!(UpdateFailure::StaleCandidate);
    }
    Ok(())
}

async fn metadata_body(mut response: reqwest::Response) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len() + chunk.len() > 2 * 1024 * 1024 {
            bail!("release metadata exceeds size limit");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn same_version(a: &str, b: &str) -> bool {
    match (semver::Version::parse(a), semver::Version::parse(b)) {
        (Ok(a), Ok(b)) => a.cmp_precedence(&b) == std::cmp::Ordering::Equal,
        _ => false,
    }
}

fn slot_hashes_or_none(info: &serde_json::Value, group: &str) -> Option<serde_json::Value> {
    update_worker::slot_hashes(info, group).ok()
}

fn validate_system_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    {
        bail!("system image name is not well-formed: {name}");
    }
    Ok(())
}

/// Whether any release ever published a versioned bundle for this system
/// image. The version suffix must parse as semver, so similarly-prefixed
/// system names (for example a `-dev` flavor) do not count.
fn system_assets_exist(releases: &[Release], system: &str) -> bool {
    let prefix = format!("pl4yrs-os-{system}-");
    releases.iter().any(|release| {
        release.assets.iter().any(|asset| {
            asset
                .name
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(".rugixb"))
                .is_some_and(|version| semver::Version::parse(version).is_ok())
        })
    })
}

fn select_candidate(
    releases: &[Release],
    build: &BuildInfo,
    channel: UpdateChannel,
    repo: &str,
) -> Result<Option<Candidate>> {
    let running = semver::Version::parse(&build.release.version).context(
        "running image version is not semantic versioning; refusing an implicit downgrade",
    )?;
    let mut candidates = Vec::new();
    for release in releases {
        if release.draft || (channel == UpdateChannel::Stable && release.prerelease) {
            continue;
        }
        let version_text = release
            .tag_name
            .strip_prefix('v')
            .unwrap_or(&release.tag_name);
        let Ok(version) = semver::Version::parse(version_text) else {
            continue;
        };
        if version.cmp_precedence(&running) != std::cmp::Ordering::Greater
            || (channel == UpdateChannel::Stable && !version.pre.is_empty())
        {
            continue;
        }
        let name = format!("pl4yrs-os-{}-{}.rugixb", build.name, version_text);
        let matches: Vec<_> = release
            .assets
            .iter()
            .filter(|asset| asset.name == name)
            .collect();
        if matches.len() > 1 {
            bail!("release contains ambiguous matching bundles");
        }
        let Some(asset) = matches.first() else {
            continue;
        };
        update_worker::validate_release_url(&asset.browser_download_url)?;
        let expected = format!(
            "https://github.com/{repo}/releases/download/{}/{}",
            release.tag_name, name
        );
        if asset.browser_download_url != expected {
            bail!("release asset URL does not match the configured repository and image");
        }
        candidates.push((
            version,
            Candidate {
                release_id: release.id,
                public: UpdateCandidate {
                    id: format!("{}:{}:{:?}", release.id, asset.id, channel),
                    version: version_text.into(),
                    tag: release.tag_name.clone(),
                    asset_name: name,
                },
                url: asset.browser_download_url.clone(),
                channel,
                system: build.name.clone(),
            },
        ));
    }
    candidates.sort_by(|a, b| a.0.cmp_precedence(&b.0));
    Ok(candidates.pop().map(|(_, candidate)| candidate))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lifecycle_service(dir: &tempfile::TempDir) -> UpdateService {
        let settings = SettingsService::new(
            dir.path().join("runtime.toml"),
            &crate::config::BackendConfig::default(),
            None,
        );
        let mut service = UpdateService::new(
            "pl4yrs/pl4yrs-os".into(),
            dir.path().join("build.json"),
            dir.path().to_owned(),
            settings,
            SendSpinService::new(
                dir.path().join("player.sock"),
                dir.path().join("player.conf"),
            ),
        )
        .unwrap();
        service.fixture_dir = Some(dir.path().to_owned());
        std::fs::write(dir.path().join("boot-id"), "boot-1\n").unwrap();
        std::fs::write(
            dir.path().join("system.json"),
            serde_json::to_vec(&system_fixture("a", "a")).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("build.json"),
            serde_json::to_vec(
                &json!({"name":"rpi-uboot-arm64","release":{"version":"0.0.2+git.dirty"}}),
            )
            .unwrap(),
        )
        .unwrap();
        service
    }

    fn system_fixture(active: &str, default: &str) -> serde_json::Value {
        json!({"boot":{"activeGroup":active,"defaultGroup":default,"groups":{"a":{},"b":{}}},"slots":{"system-b":{"hashes":{"sha512_256":"sha512-256:target"}}}})
    }

    fn lifecycle_record(dir: &tempfile::TempDir, stage: UpdateStage) -> WorkerRecord {
        let record = WorkerRecord {
            operation: UpdateOperation {
                id: "lifecycle".into(),
                stage,
                version: Some("0.0.2".into()),
                progress: Some(100.0),
                error: None,
                automatic: false,
            },
            system: Some("rpi-uboot-arm64".into()),
            action: WorkerAction::Reboot,
            boot_id: "boot-1".into(),
            origin_group: "a".into(),
            target_group: Some("b".into()),
            target_hashes: Some(json!({"sha512_256":"sha512-256:target"})),
            started_at: 0,
            finished: true,
            force: true,
            player_socket: dir.path().join("player.sock"),
            reboot_safety_failures: 0,
            reboot_consent_epoch: Some(3),
        };
        record.save(dir.path()).unwrap();
        record
    }

    #[tokio::test]
    async fn dispatch_failure_requires_recovery_but_never_overwrites_a_finished_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let service = lifecycle_service(&dir);
        let mut record = lifecycle_record(&dir, UpdateStage::Installing);
        record.finished = false;
        record.save(dir.path()).unwrap();
        let failed = service
            .dispatch_result(record.clone(), Err(anyhow::anyhow!("systemctl refused")))
            .await;
        assert!(matches!(
            failed.unwrap_err().downcast_ref::<UpdateFailure>(),
            Some(UpdateFailure::WorkerFailure(_))
        ));
        let persisted = WorkerRecord::read(dir.path()).unwrap().unwrap();
        assert_eq!(persisted.operation.stage, UpdateStage::RecoveryRequired);
        assert!(persisted.finished);

        let mut record = lifecycle_record(&dir, UpdateStage::Installing);
        record.operation.stage = UpdateStage::RebootPending;
        record.save(dir.path()).unwrap();
        let raced = service
            .dispatch_result(record.clone(), Err(anyhow::anyhow!("ambiguous start")))
            .await;
        assert!(raced.is_err());
        let persisted = WorkerRecord::read(dir.path()).unwrap().unwrap();
        assert_eq!(persisted.operation.stage, UpdateStage::RebootPending);
    }

    #[tokio::test]
    async fn reboot_pending_survives_out_of_band_reboot_to_the_origin_slot() {
        let dir = tempfile::tempdir().unwrap();
        let service = lifecycle_service(&dir);
        let mut record = lifecycle_record(&dir, UpdateStage::RebootPending);
        std::fs::write(dir.path().join("boot-id"), "boot-2\n").unwrap();
        service.reconcile(&mut record).await.unwrap();
        assert_eq!(record.operation.stage, UpdateStage::RebootPending);
        assert_eq!(record.boot_id, "boot-2");
        assert!(!record.force);
        assert_eq!(record.reboot_consent_epoch, None);
    }

    #[tokio::test]
    async fn out_of_band_boot_of_the_staged_target_enters_verification_then_completes() {
        let dir = tempfile::tempdir().unwrap();
        let service = lifecycle_service(&dir);
        let mut record = lifecycle_record(&dir, UpdateStage::RebootPending);
        std::fs::write(dir.path().join("boot-id"), "boot-2\n").unwrap();
        std::fs::write(
            dir.path().join("system.json"),
            serde_json::to_vec(&system_fixture("b", "a")).unwrap(),
        )
        .unwrap();
        service.reconcile(&mut record).await.unwrap();
        assert_eq!(record.operation.stage, UpdateStage::VerifyingBoot);

        std::fs::write(
            dir.path().join("system.json"),
            serde_json::to_vec(&system_fixture("b", "b")).unwrap(),
        )
        .unwrap();
        service.reconcile(&mut record).await.unwrap();
        assert_eq!(record.operation.stage, UpdateStage::Completed);
        assert_eq!(record.boot_id, "boot-2");
    }

    #[tokio::test]
    async fn rebooting_reconciles_rollback_and_identity_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let service = lifecycle_service(&dir);
        std::fs::write(dir.path().join("boot-id"), "boot-2\n").unwrap();
        std::fs::write(
            dir.path().join("system.json"),
            serde_json::to_vec(&system_fixture("a", "a")).unwrap(),
        )
        .unwrap();
        let mut record = lifecycle_record(&dir, UpdateStage::Rebooting);
        service.reconcile(&mut record).await.unwrap();
        assert_eq!(record.operation.stage, UpdateStage::RolledBack);
        assert_eq!(record.boot_id, "boot-2");

        let mut record = lifecycle_record(&dir, UpdateStage::Rebooting);
        std::fs::write(
            dir.path().join("system.json"),
            serde_json::to_vec(&system_fixture("b", "b")).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("build.json"),
            serde_json::to_vec(
                &json!({"name":"rpi-uboot-arm64","release":{"version":"0.0.3+unexpected"}}),
            )
            .unwrap(),
        )
        .unwrap();
        service.reconcile(&mut record).await.unwrap();
        assert_eq!(record.operation.stage, UpdateStage::RecoveryRequired);
        assert!(
            record
                .operation
                .error
                .as_deref()
                .is_some_and(|error| error.contains("does not match"))
        );
    }

    #[tokio::test]
    async fn installing_across_a_boot_boundary_requires_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let service = lifecycle_service(&dir);
        let mut record = lifecycle_record(&dir, UpdateStage::Installing);
        record.finished = false;
        std::fs::write(dir.path().join("boot-id"), "boot-2\n").unwrap();
        service.reconcile(&mut record).await.unwrap();
        assert_eq!(record.operation.stage, UpdateStage::RecoveryRequired);
        assert_eq!(record.boot_id, "boot-2");
    }

    #[test]
    fn build_metadata_does_not_change_release_identity() {
        assert!(same_version("0.0.2-dev.123", "0.0.2-dev.123+gabcdef.dirty"));
        assert!(!same_version("0.0.2-dev.123", "0.0.2-dev.124+gabcdef"));
        assert!(!same_version("legacy", "0.0.2"));
    }

    #[test]
    fn worker_observed_playback_resets_the_full_idle_interval_once_per_receipt() {
        let now = Instant::now();
        let duration = Duration::from_secs(1800);
        let mut idle = IdleTimer::default();
        idle.observe_receipt("operation-1", 0);
        assert_eq!(idle.remaining(now, true, duration), Some(duration));
        assert_eq!(
            idle.remaining(now + duration, true, duration),
            Some(Duration::ZERO)
        );
        idle.observe_receipt("operation-1", 1);
        assert_eq!(
            idle.remaining(now + duration, true, duration),
            Some(duration)
        );
        idle.observe_receipt("operation-1", 1);
        assert_eq!(
            idle.remaining(now + duration + Duration::from_secs(60), true, duration),
            Some(duration - Duration::from_secs(60))
        );
        idle.observe_receipt("operation-1", 2);
        assert_eq!(
            idle.remaining(now + duration + Duration::from_secs(60), true, duration),
            Some(duration)
        );
    }

    #[test]
    fn automatic_preflight_retry_is_bounded_and_new_candidates_reset_it() {
        let now = Instant::now();
        let mut retry = AutoRetry::default();
        assert!(retry.ready("candidate-a", now));
        assert_eq!(retry.failed(now), Duration::from_secs(30));
        assert!(!retry.ready("candidate-a", now + Duration::from_secs(29)));
        assert!(retry.ready("candidate-a", now + Duration::from_secs(30)));
        for _ in 0..20 {
            retry.failed(now);
        }
        assert_eq!(retry.failed(now), Duration::from_secs(3600));
        assert!(retry.ready("candidate-b", now));
        assert_eq!(retry.failed(now), Duration::from_secs(30));
    }

    #[test]
    fn idle_requires_an_uninterrupted_interval() {
        let now = Instant::now();
        let duration = Duration::from_secs(1800);
        let mut timer = IdleTimer::default();
        assert_eq!(timer.remaining(now, true, duration), Some(duration));
        assert_eq!(
            timer.remaining(now + duration, true, duration),
            Some(Duration::ZERO)
        );
        assert_eq!(timer.remaining(now + duration, false, duration), None);
        assert_eq!(
            timer.remaining(now + duration, true, duration),
            Some(duration)
        );
    }

    #[test]
    fn release_revalidation_rejects_replaced_or_ineligible_assets_for_every_system() {
        for system in ["rpi-uboot-arm64", "rpi-tryboot-arm64-dev"] {
            let build = BuildInfo {
                name: system.into(),
                release: BuildRelease {
                    version: "0.0.1+running".into(),
                },
            };
            let release = || {
                serde_json::from_value::<Release>(json!({"id":1,"tag_name":"v0.0.2","assets":[{"id":2,"name":format!("pl4yrs-os-{system}-0.0.2.rugixb"),"browser_download_url":format!("https://github.com/pl4yrs/pl4yrs-os/releases/download/v0.0.2/pl4yrs-os-{system}-0.0.2.rugixb")}]})).unwrap()
            };
            let candidate = select_candidate(
                &[release()],
                &build,
                UpdateChannel::Stable,
                "pl4yrs/pl4yrs-os",
            )
            .unwrap()
            .unwrap();
            revalidate_candidate(&candidate, release(), &build, "pl4yrs/pl4yrs-os").unwrap();
            let mut replaced = release();
            replaced.assets[0].id = 3;
            assert!(
                revalidate_candidate(&candidate, replaced, &build, "pl4yrs/pl4yrs-os").is_err()
            );
            let mut draft = release();
            draft.draft = true;
            assert!(revalidate_candidate(&candidate, draft, &build, "pl4yrs/pl4yrs-os").is_err());
            let mut pre = release();
            pre.prerelease = true;
            assert!(revalidate_candidate(&candidate, pre, &build, "pl4yrs/pl4yrs-os").is_err());
            let mut duplicate = release();
            duplicate.assets.push(Asset {
                id: 3,
                name: duplicate.assets[0].name.clone(),
                browser_download_url: duplicate.assets[0].browser_download_url.clone(),
            });
            assert!(
                revalidate_candidate(&candidate, duplicate, &build, "pl4yrs/pl4yrs-os").is_err()
            );
            let mut wrong_url = release();
            wrong_url.assets[0]
                .browser_download_url
                .push_str("?override=1");
            assert!(
                revalidate_candidate(&candidate, wrong_url, &build, "pl4yrs/pl4yrs-os").is_err()
            );
            let current = BuildInfo {
                name: system.into(),
                release: BuildRelease {
                    version: "0.0.2+different".into(),
                },
            };
            assert!(
                select_candidate(
                    &[release()],
                    &current,
                    UpdateChannel::Stable,
                    "pl4yrs/pl4yrs-os"
                )
                .unwrap()
                .is_none()
            );
            let unknown = BuildInfo {
                name: system.into(),
                release: BuildRelease {
                    version: "unknown".into(),
                },
            };
            assert!(
                select_candidate(
                    &[release()],
                    &unknown,
                    UpdateChannel::Stable,
                    "pl4yrs/pl4yrs-os"
                )
                .is_err()
            );
        }
    }

    #[test]
    fn release_selection_preserves_full_system_name_and_semver_order() {
        let build = BuildInfo {
            name: "rpi-uboot-arm64".into(),
            release: BuildRelease {
                version: "0.0.1".into(),
            },
        };
        let release = |id, version: &str, system: &str| {
            serde_json::from_value::<Release>(json!({"id":id,"tag_name":format!("v{version}"),"assets":[{"id":id,"name":format!("pl4yrs-os-{system}-{version}.rugixb"),"browser_download_url":format!("https://github.com/pl4yrs/pl4yrs-os/releases/download/v{version}/pl4yrs-os-{system}-{version}.rugixb")}]})).unwrap()
        };
        let selected = select_candidate(
            &[
                release(3, "0.0.3", "rpi-uboot-arm64-dev"),
                release(2, "0.0.2", "rpi-uboot-arm64"),
                release(1, "0.0.4", "rpi-uboot-arm64"),
            ],
            &build,
            UpdateChannel::Stable,
            "pl4yrs/pl4yrs-os",
        )
        .unwrap()
        .unwrap();
        assert_eq!(selected.public.version, "0.0.4");
        assert!(
            select_candidate(
                &[release(3, "0.0.3-dev.1", "rpi-uboot-arm64")],
                &build,
                UpdateChannel::Stable,
                "pl4yrs/pl4yrs-os"
            )
            .unwrap()
            .is_none()
        );
        assert!(
            select_candidate(
                &[release(3, "0.0.3-dev.1", "rpi-uboot-arm64")],
                &build,
                UpdateChannel::Prerelease,
                "pl4yrs/pl4yrs-os"
            )
            .unwrap()
            .is_some()
        );
    }

    fn asset_release(system: &str, version_text: &str) -> Release {
        serde_json::from_value::<Release>(json!({"id":1,"tag_name":format!("v{version_text}"),"assets":[{"id":2,"name":format!("pl4yrs-os-{system}-{version_text}.rugixb"),"browser_download_url":format!("https://github.com/pl4yrs/pl4yrs-os/releases/download/v{version_text}/pl4yrs-os-{system}-{version_text}.rugixb")}]})).unwrap()
    }

    #[test]
    fn unpublished_system_detection_ignores_prefixed_flavors_and_non_semver_assets() {
        assert!(system_assets_exist(
            &[asset_release("rpi-tryboot-arm64", "0.0.1")],
            "rpi-tryboot-arm64"
        ));
        assert!(system_assets_exist(
            &[asset_release("rpi-tryboot-arm64-dev", "0.0.1-dev.1")],
            "rpi-tryboot-arm64-dev"
        ));
        // A `-dev` flavor's assets share the production prefix but must not count for it.
        assert!(!system_assets_exist(
            &[asset_release("rpi-tryboot-arm64-dev", "0.0.1-dev.1")],
            "rpi-tryboot-arm64"
        ));
        assert!(!system_assets_exist(
            &[asset_release("rpi-tryboot-arm64", "0.0.1")],
            "rpi-tryboot-arm64-dev"
        ));
        assert!(!system_assets_exist(
            &[asset_release("rpi-uboot-arm64", "0.0.1")],
            "rpi-tryboot-arm64"
        ));
        assert!(!system_assets_exist(&[], "rpi-tryboot-arm64"));
        let mut non_semver = asset_release("rpi-tryboot-arm64", "0.0.1");
        non_semver.assets[0].name = "pl4yrs-os-rpi-tryboot-arm64-latest.rugixb".into();
        assert!(!system_assets_exist(&[non_semver], "rpi-tryboot-arm64"));
        let mut not_bundle = asset_release("rpi-tryboot-arm64", "0.0.1");
        not_bundle.assets[0].name = "pl4yrs-os-rpi-tryboot-arm64-0.0.1.img.xz".into();
        assert!(!system_assets_exist(&[not_bundle], "rpi-tryboot-arm64"));
    }

    #[test]
    fn system_name_validation_rejects_malformed_names() {
        for name in ["rpi-uboot-arm64", "rpi-tryboot-arm64-dev", "a"] {
            validate_system_name(name).unwrap();
        }
        for name in [
            "",
            "has space",
            "has/slash",
            "has\tsomething",
            &"x".repeat(65),
        ] {
            assert!(validate_system_name(name).is_err(), "input: {name:?}");
        }
    }
}
