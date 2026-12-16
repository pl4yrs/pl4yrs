use super::{
    sendspin::{DEFAULT_SENDSPIN_SOCK, SendSpinService},
    settings::atomic_write,
};
use anyhow::{Context, Result, bail};
use pl4yrs_api::updates::{UpdateCapabilities, UpdateOperation, UpdateStage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

pub const DEFAULT_STATE_DIR: &str = "/var/lib/pl4yrs-backend";
pub const RUGIX: &str = "/usr/bin/rugix-ctrl";
pub const SYSTEMCTL: &str = "/usr/bin/systemctl";

struct WorkerRuntime {
    rugix: PathBuf,
    boot_id_path: PathBuf,
}

impl Default for WorkerRuntime {
    fn default() -> Self {
        Self {
            rugix: RUGIX.into(),
            boot_id_path: "/proc/sys/kernel/random/boot_id".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkerAction {
    Install { url: String },
    Reboot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerRecord {
    pub operation: UpdateOperation,
    #[serde(default)]
    pub system: Option<String>,
    pub action: WorkerAction,
    pub boot_id: String,
    pub origin_group: String,
    pub target_group: Option<String>,
    pub target_hashes: Option<Value>,
    pub started_at: u64,
    pub finished: bool,
    pub force: bool,
    #[serde(default = "default_player_socket")]
    pub player_socket: PathBuf,
    #[serde(default)]
    pub reboot_safety_failures: u64,
    #[serde(default)]
    pub reboot_consent_epoch: Option<u64>,
}

fn default_player_socket() -> PathBuf {
    DEFAULT_SENDSPIN_SOCK.into()
}

impl WorkerRecord {
    pub fn manual_reboot_consent_valid(&self, idle_epoch: u64) -> bool {
        self.force || self.reboot_consent_epoch == Some(idle_epoch)
    }

    pub fn prepare_reboot(&mut self, force: bool, boot_id: String, player_socket: PathBuf) {
        self.action = WorkerAction::Reboot;
        self.force = force;
        self.boot_id = boot_id;
        self.player_socket = player_socket;
        self.operation.stage = UpdateStage::Rebooting;
        self.operation.error = None;
        self.started_at = unix_now();
        self.finished = false;
    }

    pub fn read(dir: &Path) -> Result<Option<Self>> {
        match std::fs::read(dir.join("operation.json")) {
            Ok(bytes) => Ok(Some(
                serde_json::from_slice(&bytes).context("invalid persisted update operation")?,
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        atomic_write(&dir.join("operation.json"), &serde_json::to_vec(self)?)?;
        Ok(())
    }
}

pub fn operation_lock(dir: &Path) -> Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("operation.lock"))?;
    lock.try_lock()
        .context("another update operation is active")?;
    Ok(lock)
}

pub async fn boot_id() -> Result<String> {
    Ok(tokio::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .await?
        .trim()
        .to_owned())
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub async fn management_capabilities() -> UpdateCapabilities {
    match query_daemon_with(Path::new(RUGIX)).await {
        Ok(capabilities) => capabilities,
        Err(error) => UpdateCapabilities {
            reason: Some(format!("{error:#}")),
            ..Default::default()
        },
    }
}

fn daemon_capabilities(info: &Value) -> Result<UpdateCapabilities> {
    if info["dangerouslyInsecure"].as_bool() != Some(false) {
        bail!("secure Rugix daemon policy is unavailable");
    }
    for feature in ["factoryReset", "systemCommit", "appLifecycle"] {
        if info["features"][feature].as_bool() != Some(false) {
            bail!("Rugix daemon exposes an unexpected privileged feature: {feature}");
        }
    }
    let reboot = info["features"]["systemReboot"]
        .as_bool()
        .context("Rugix reboot capability is unknown")?;
    Ok(UpdateCapabilities {
        updates: true,
        reboot,
        reason: (!reboot).then(|| "Rugix daemon reboot permission is disabled".into()),
    })
}

async fn query_daemon_with(program: &Path) -> Result<UpdateCapabilities> {
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        Command::new(program)
            .args(["daemon", "info", "--json"])
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    if !output.status.success() {
        bail!("Rugix daemon is unavailable or access was denied");
    }
    if output.stdout.len() > 65536 {
        bail!("Rugix daemon response is too large");
    }
    daemon_capabilities(
        &serde_json::from_slice(&output.stdout).context("invalid Rugix daemon information")?,
    )
}

pub async fn query_system() -> Result<Value> {
    query_system_with(Path::new(RUGIX)).await
}

async fn query_system_with(program: &Path) -> Result<Value> {
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        Command::new(program)
            .args(["system", "info", "--json"])
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    if !output.status.success() {
        bail!("unable to query Rugix system state");
    }
    serde_json::from_slice(&output.stdout).context("invalid Rugix system state")
}

pub fn boot_groups(info: &Value) -> Result<(String, String)> {
    let boot = &info["boot"];
    let active = boot["activeGroup"]
        .as_str()
        .context("active boot group is unknown")?;
    let default = boot["defaultGroup"]
        .as_str()
        .context("default boot group is unknown")?;
    if active != default {
        bail!("trial system must be committed before another system operation");
    }
    let groups = boot["groups"]
        .as_object()
        .context("boot groups are unknown")?;
    if groups.len() != 2 || !groups.contains_key(active) {
        bail!("expected an A/B system");
    }
    let spare = groups
        .keys()
        .find(|name| name.as_str() != active)
        .context("spare group is unknown")?;
    if !["a", "b"].contains(&active) || !["a", "b"].contains(&spare.as_str()) {
        bail!("unsupported boot group names");
    }
    Ok((active.to_owned(), spare.clone()))
}

pub fn slot_hashes(info: &Value, group: &str) -> Result<Value> {
    let hashes = &info["slots"][format!("system-{group}")]["hashes"];
    if hashes.as_object().is_none_or(|hashes| hashes.is_empty()) {
        bail!("target slot hashes are unavailable");
    }
    Ok(hashes.clone())
}

pub async fn start_worker() -> Result<()> {
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        Command::new(SYSTEMCTL)
            .args([
                "--no-ask-password",
                "start",
                "--job-mode=fail",
                "pl4yrs-update-worker.service",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    if !output.status.success() {
        bail!(
            "unable to start update worker: {}",
            String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(1024)
                .collect::<String>()
        );
    }
    Ok(())
}

pub async fn run(dir: &Path) -> Result<()> {
    run_with_runtime(dir, &WorkerRuntime::default()).await
}

async fn run_with_runtime(dir: &Path, runtime: &WorkerRuntime) -> Result<()> {
    let _lock = operation_lock(dir)?;
    let mut record = WorkerRecord::read(dir)?.context("no update operation was submitted")?;
    let current_boot = tokio::fs::read_to_string(&runtime.boot_id_path).await?;
    if record.finished || record.boot_id != current_boot.trim() {
        bail!("refusing to replay an old update operation");
    }
    let stage_matches = matches!(
        (&record.action, record.operation.stage),
        (WorkerAction::Install { .. }, UpdateStage::Installing)
            | (WorkerAction::Reboot, UpdateStage::Rebooting)
    );
    if !stage_matches {
        bail!("refusing to replay an operation in an unexpected stage");
    }
    let result = execute(dir, &mut record, runtime).await;
    record.finished = true;
    if let Err(error) = &result {
        record.operation.stage = UpdateStage::RecoveryRequired;
        record.operation.error = Some(format!("{error:#}"));
    }
    record.save(dir)?;
    result
}

async fn execute(dir: &Path, record: &mut WorkerRecord, runtime: &WorkerRuntime) -> Result<()> {
    let capabilities = query_daemon_with(&runtime.rugix).await?;
    if !capabilities.updates || !capabilities.reboot {
        bail!("secure Rugix update/reboot capability is unavailable");
    }
    let info = query_system_with(&runtime.rugix).await?;
    let (active, spare) = boot_groups(&info)?;
    if active != record.origin_group {
        bail!("active boot group changed since operation was submitted");
    }
    if let Some(target) = &record.target_group
        && *target != spare
    {
        bail!("target group is no longer the spare");
    }
    match &record.action {
        WorkerAction::Install { url } => {
            validate_release_url(url)?;
            let target = record
                .target_group
                .as_deref()
                .context("installation target is missing")?;
            let mut child = Command::new(&runtime.rugix)
                .args([
                    "update",
                    "install",
                    "--reboot",
                    "no",
                    "--boot-group",
                    target,
                    url,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("unable to execute Rugix")?;
            let stdout = child.stdout.take().context("missing progress output")?;
            let stderr = child.stderr.take().context("missing diagnostic output")?;
            let diagnostics = tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut retained = Vec::new();
                let mut buffer = [0u8; 4096];
                loop {
                    let count = reader.read(&mut buffer).await?;
                    if count == 0 {
                        break;
                    }
                    let keep = count.min(8192usize.saturating_sub(retained.len()));
                    retained.extend_from_slice(&buffer[..keep]);
                }
                Ok::<_, std::io::Error>(retained)
            });
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = Vec::new();
                let count = (&mut reader)
                    .take(65537)
                    .read_until(b'\n', &mut line)
                    .await?;
                if count == 0 {
                    break;
                }
                if count > 65536 {
                    bail!("Rugix progress frame exceeds limit; installation state is uncertain");
                }
                if let Some(progress) = parse_progress(&line) {
                    record.operation.progress = Some(progress);
                    record.save(dir)?;
                }
            }
            let exit = child.wait().await?;
            let diagnostic = diagnostics.await??;
            if !exit.success() {
                bail!(
                    "Rugix installation failed: {}",
                    String::from_utf8_lossy(&diagnostic)
                );
            }
            record.target_hashes = Some(slot_hashes(
                &query_system_with(&runtime.rugix).await?,
                target,
            )?);
            record.operation.progress = Some(100.0);
            record.operation.stage = UpdateStage::RebootPending;
        }
        WorkerAction::Reboot => {
            let mut command = Command::new(&runtime.rugix);
            command.args(["system", "reboot"]);
            if let Some(target) = &record.target_group {
                if record.target_hashes.as_ref() != Some(&slot_hashes(&info, target)?) {
                    bail!("staged update identity changed; refusing reboot");
                }
                command.arg("--spare");
            }
            record.operation.stage = UpdateStage::Rebooting;
            record.save(dir)?;
            if !record.force && !SendSpinService::confirm_idle_at(&record.player_socket).await {
                record.operation.stage = if record.target_group.is_some() {
                    UpdateStage::RebootPending
                } else {
                    UpdateStage::Failed
                };
                record.operation.error = Some("Reboot deferred: player is active, unknown or unavailable at the final safety check".into());
                record.reboot_safety_failures = record
                    .reboot_safety_failures
                    .checked_add(1)
                    .context("reboot safety counter exhausted")?;
                return Ok(());
            }
            let status = tokio::time::timeout(
                Duration::from_secs(15),
                command
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .status(),
            )
            .await??;
            if !status.success() {
                bail!("Rugix reboot request failed");
            }
        }
    }
    Ok(())
}

pub fn parse_progress(line: &[u8]) -> Option<f64> {
    let event: Value = serde_json::from_slice(line).ok()?;
    if event["event"] != "UpdateProgress" {
        return None;
    }
    event["progress"]
        .as_f64()
        .filter(|p| p.is_finite() && (0.0..=100.0).contains(p))
}

pub fn validate_release_url(url: &str) -> Result<()> {
    let url = reqwest::Url::parse(url)?;
    if url.scheme() != "https"
        || url.host_str() != Some("github.com")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("update source must be an HTTPS GitHub release asset");
    }
    let segments: Vec<_> = url
        .path_segments()
        .context("invalid release URL")?
        .collect();
    if segments.len() != 6
        || segments[0].is_empty()
        || segments[1].is_empty()
        || segments[2..4] != ["releases", "download"]
        || !segments[5].ends_with(".rugixb")
    {
        bail!("update source is not a release bundle");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn daemon_policy_must_be_secure_and_narrow() {
        let secure = json!({"dangerouslyInsecure":false,"features":{"factoryReset":false,"systemCommit":false,"systemReboot":true,"appLifecycle":false}});
        let caps = daemon_capabilities(&secure).unwrap();
        assert!(caps.updates && caps.reboot);
        for pointer in [
            "/dangerouslyInsecure",
            "/features/factoryReset",
            "/features/systemCommit",
            "/features/appLifecycle",
        ] {
            let mut unsafe_policy = secure.clone();
            *unsafe_policy.pointer_mut(pointer).unwrap() = json!(true);
            assert!(daemon_capabilities(&unsafe_policy).is_err());
        }
        assert!(daemon_capabilities(&json!({})).is_err());
        let mut no_reboot = secure;
        no_reboot["features"]["systemReboot"] = json!(false);
        let caps = daemon_capabilities(&no_reboot).unwrap();
        assert!(caps.updates && !caps.reboot);
        assert!(caps.reason.is_some());
    }

    async fn player_reply(path: &Path, state: &str) -> tokio::task::JoinHandle<()> {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::UnixListener::bind(path).unwrap();
        let response = format!("state: {state}\n");
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut command = String::new();
            socket.read_line(&mut command).await.unwrap();
            assert_eq!(command, "status\n");
            socket
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        })
    }

    fn fixture() -> (tempfile::TempDir, WorkerRuntime) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("rugix");
        std::fs::write(
            &script,
            r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
printf '%s\n' "$*" >> "$dir/calls"
if [ "$1 $2" = "daemon info" ]; then
    printf '%s\n' '{"dangerouslyInsecure":false,"features":{"factoryReset":false,"systemCommit":false,"systemReboot":true,"appLifecycle":false}}'
elif [ "$1 $2" = "system info" ]; then
    cat "$dir/system.json"
elif [ "$1 $2" = "update install" ]; then
    printf '%s\n' '{"event":"UpdateProgress","progress":100}'
    if [ -f "$dir/fail" ]; then exit 1; fi
    cp "$dir/installed.json" "$dir/system.json"
elif [ "$1 $2" = "system reboot" ]; then
    touch "$dir/reboot-requested"
else
    exit 1
fi
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let info = json!({"boot":{"activeGroup":"a","defaultGroup":"a","groups":{"a":{},"b":{}}},"slots":{"system-b":{"hashes":{"sha512_256":"before"}}}});
        let mut installed = info.clone();
        installed["slots"]["system-b"]["hashes"]["sha512_256"] = json!("after");
        std::fs::write(
            dir.path().join("system.json"),
            serde_json::to_vec(&info).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("installed.json"),
            serde_json::to_vec(&installed).unwrap(),
        )
        .unwrap();
        let boot_id_path = dir.path().join("boot-id");
        std::fs::write(&boot_id_path, "boot-1\n").unwrap();
        let record = WorkerRecord {
            operation: UpdateOperation {
                id: "test-operation".into(),
                stage: UpdateStage::Installing,
                version: Some("0.0.2".into()),
                progress: None,
                error: None,
                automatic: false,
            },
            system: Some("rpi-uboot-arm64".into()),
            action: WorkerAction::Install {
                url: "https://github.com/pl4yrs/pl4yrs-os/releases/download/v0.0.2/system.rugixb"
                    .into(),
            },
            boot_id: "boot-1".into(),
            origin_group: "a".into(),
            target_group: Some("b".into()),
            target_hashes: None,
            started_at: unix_now(),
            finished: false,
            force: false,
            player_socket: dir.path().join("player.sock"),
            reboot_safety_failures: 0,
            reboot_consent_epoch: None,
        };
        record.save(dir.path()).unwrap();
        (
            dir,
            WorkerRuntime {
                rugix: script,
                boot_id_path,
            },
        )
    }

    #[tokio::test]
    async fn install_receipt_requires_success_and_secure_arguments_and_cannot_replay() {
        let (dir, runtime) = fixture();
        run_with_runtime(dir.path(), &runtime).await.unwrap();
        let record = WorkerRecord::read(dir.path()).unwrap().unwrap();
        assert_eq!(record.operation.stage, UpdateStage::RebootPending);
        assert_eq!(record.operation.progress, Some(100.0));
        assert!(record.finished);
        assert_eq!(record.target_hashes, Some(json!({"sha512_256":"after"})));
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(calls.contains("update install --reboot no --boot-group b https://github.com/"));
        assert!(!calls.contains("insecure"));
        assert!(!calls.contains("bundle-hash"));
        assert!(!dir.path().join("reboot-requested").exists());
        assert!(run_with_runtime(dir.path(), &runtime).await.is_err());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("calls")).unwrap(),
            calls
        );
    }

    #[tokio::test]
    async fn progress_one_hundred_does_not_override_failure() {
        let (dir, runtime) = fixture();
        std::fs::write(dir.path().join("fail"), "").unwrap();
        assert!(run_with_runtime(dir.path(), &runtime).await.is_err());
        let record = WorkerRecord::read(dir.path()).unwrap().unwrap();
        assert_eq!(record.operation.stage, UpdateStage::RecoveryRequired);
        assert_eq!(record.operation.progress, Some(100.0));
        assert!(record.target_hashes.is_none());
        assert!(!dir.path().join("reboot-requested").exists());
    }

    #[tokio::test]
    async fn reboot_rejects_a_changed_staged_slot() {
        let (dir, runtime) = fixture();
        run_with_runtime(dir.path(), &runtime).await.unwrap();
        let mut record = WorkerRecord::read(dir.path()).unwrap().unwrap();
        record.action = WorkerAction::Reboot;
        record.operation.stage = UpdateStage::Rebooting;
        record.finished = false;
        record.target_hashes = Some(json!({"sha512_256":"unexpected"}));
        record.save(dir.path()).unwrap();
        assert!(run_with_runtime(dir.path(), &runtime).await.is_err());
        assert!(!dir.path().join("reboot-requested").exists());
        assert_eq!(
            WorkerRecord::read(dir.path())
                .unwrap()
                .unwrap()
                .operation
                .stage,
            UpdateStage::RecoveryRequired
        );
    }

    #[tokio::test]
    async fn final_reboot_check_defers_playing_unknown_and_unavailable_status() {
        for state in [Some("playing"), Some("buffering"), Some("unknown"), None] {
            let (dir, runtime) = fixture();
            run_with_runtime(dir.path(), &runtime).await.unwrap();
            let mut record = WorkerRecord::read(dir.path()).unwrap().unwrap();
            record.prepare_reboot(false, "boot-1".into(), record.player_socket.clone());
            record.save(dir.path()).unwrap();
            let player = match state {
                Some(state) => Some(player_reply(&record.player_socket, state).await),
                None => None,
            };
            run_with_runtime(dir.path(), &runtime).await.unwrap();
            if let Some(player) = player {
                player.await.unwrap();
            }
            let mut deferred = WorkerRecord::read(dir.path()).unwrap().unwrap();
            assert_eq!(deferred.operation.stage, UpdateStage::RebootPending);
            assert_eq!(deferred.reboot_safety_failures, 1);
            assert!(deferred.finished && deferred.operation.error.is_some());
            assert!(!dir.path().join("reboot-requested").exists());
            deferred.prepare_reboot(true, "boot-1".into(), deferred.player_socket.clone());
            deferred.save(dir.path()).unwrap();
            run_with_runtime(dir.path(), &runtime).await.unwrap();
            assert!(dir.path().join("reboot-requested").exists());
        }
    }

    #[test]
    fn manual_reboot_consent_requires_an_uninterrupted_idle_epoch() {
        let (dir, _) = fixture();
        let mut record = WorkerRecord::read(dir.path()).unwrap().unwrap();
        record.force = false;
        record.reboot_consent_epoch = Some(7);
        assert!(record.manual_reboot_consent_valid(7));
        assert!(!record.manual_reboot_consent_valid(8));
        record.reboot_consent_epoch = None;
        assert!(!record.manual_reboot_consent_valid(7));
        record.force = true;
        assert!(record.manual_reboot_consent_valid(8));
    }

    #[test]
    fn preparing_another_reboot_does_not_inherit_force_confirmation() {
        let (dir, _) = fixture();
        let mut record = WorkerRecord::read(dir.path()).unwrap().unwrap();
        record.force = true;
        record.operation.error = Some("previous request".into());
        record.prepare_reboot(false, "next-boot".into(), "configured-player.sock".into());
        assert!(!record.force);
        assert!(record.operation.error.is_none());
        assert_eq!(
            record.player_socket,
            PathBuf::from("configured-player.sock")
        );
    }

    #[tokio::test]
    async fn valid_staged_reboot_explicitly_targets_spare() {
        let (dir, runtime) = fixture();
        run_with_runtime(dir.path(), &runtime).await.unwrap();
        let mut record = WorkerRecord::read(dir.path()).unwrap().unwrap();
        record.prepare_reboot(false, "boot-1".into(), record.player_socket.clone());
        record.save(dir.path()).unwrap();
        let player = player_reply(&record.player_socket, "paused").await;
        run_with_runtime(dir.path(), &runtime).await.unwrap();
        player.await.unwrap();
        assert!(dir.path().join("reboot-requested").exists());
        assert!(
            std::fs::read_to_string(dir.path().join("calls"))
                .unwrap()
                .contains("system reboot --spare")
        );
    }

    #[test]
    fn progress_requires_a_valid_known_event_and_finite_percentage() {
        assert_eq!(
            parse_progress(br#"{"event":"UpdateProgress","progress":42.5}"#),
            Some(42.5)
        );
        for line in [
            br#"{"event":"Other","progress":1}"#.as_slice(),
            br#"{"event":"UpdateProgress","progress":101}"#,
            b"not json",
        ] {
            assert_eq!(parse_progress(line), None);
        }
    }

    #[test]
    fn boot_validation_rejects_trial_and_non_ab_layouts() {
        let mut info =
            json!({"boot":{"activeGroup":"a","defaultGroup":"a","groups":{"a":{},"b":{}}}});
        assert_eq!(boot_groups(&info).unwrap(), ("a".into(), "b".into()));
        info["boot"]["defaultGroup"] = json!("b");
        assert!(boot_groups(&info).is_err());
        assert!(slot_hashes(&info, "b").is_err());
    }

    #[test]
    fn source_validation_rejects_arbitrary_network_and_local_paths() {
        assert!(
            validate_release_url(
                "https://github.com/pl4yrs/pl4yrs-os/releases/download/v1.0.0/system.rugixb"
            )
            .is_ok()
        );
        for url in [
            "http://github.com/a/b/releases/download/v1/x.rugixb",
            "file:///tmp/system.rugixb",
            "https://localhost/a.rugixb",
            "https://github.com/a/b/releases/download/v1/x.img.xz",
            "https://evil@github.com/a/b/releases/download/v1/x.rugixb",
        ] {
            assert!(validate_release_url(url).is_err());
        }
    }

    #[test]
    fn worker_lock_excludes_other_clients() {
        let dir = tempfile::tempdir().unwrap();
        let lock = operation_lock(dir.path()).unwrap();
        assert!(operation_lock(dir.path()).is_err());
        drop(lock);
        assert!(operation_lock(dir.path()).is_ok());
    }
}
