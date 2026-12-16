use pl4yrs_api::system::{SetSsh, SshResult, SshStatus};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::Mutex;

#[derive(Debug, thiserror::Error)]
pub enum SshError {
    #[error("disabling SSH requires explicit confirmation; the current remote session may end")]
    ConfirmationRequired,
    #[error("SSH management is unavailable: {0}")]
    Unavailable(String),
    #[error(
        "provision an authorized public key through first-boot configuration before enabling SSH"
    )]
    ProvisioningRequired,
    #[error("SSH operation failed: {0}")]
    OperationFailed(String),
}

#[derive(Clone)]
pub struct SshService {
    command: PathBuf,
    marker: PathBuf,
    result: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl Default for SshService {
    fn default() -> Self {
        Self {
            command: "/usr/bin/systemctl".into(),
            marker: "/etc/pl4yrs/ssh.enabled".into(),
            result: "/run/pl4yrs-system/ssh-result.json".into(),
            lock: Arc::new(Mutex::new(())),
        }
    }
}

impl SshService {
    pub async fn status(&self) -> Result<SshStatus, SshError> {
        let output = self
            .run(&["show", "--property=ActiveState", "--value", "ssh.service"])
            .await?;
        if !output.status.success() {
            return Err(SshError::Unavailable(
                "ssh.service could not be queried".into(),
            ));
        }
        let configured = match tokio::fs::metadata(&self.marker).await {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(SshError::Unavailable(e.to_string())),
        };
        Ok(SshStatus {
            configured,
            service_state: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            last_result: self.last_result().await,
        })
    }

    pub async fn set(&self, request: SetSsh) -> Result<SshStatus, SshError> {
        if !request.enabled && !request.confirm_disable {
            return Err(SshError::ConfirmationRequired);
        }
        let _guard = self.lock.lock().await;
        let unit = if request.enabled {
            "pl4yrs-ssh-enable.service"
        } else {
            "pl4yrs-ssh-disable.service"
        };
        let output = self
            .run(&["--no-ask-password", "start", "--job-mode=fail", unit])
            .await?;
        if !output.status.success() {
            let expected = if request.enabled { "enable" } else { "disable" };
            if self.last_result().await.is_some_and(|result| {
                result.action == expected && result.result == "provisioning_required"
            }) {
                return Err(SshError::ProvisioningRequired);
            }
            return Err(SshError::OperationFailed(
                String::from_utf8_lossy(&output.stderr)
                    .chars()
                    .take(1024)
                    .collect(),
            ));
        }
        let status = self.status().await?;
        let running = status.service_state == "active";
        if status.configured != request.enabled || running != request.enabled {
            return Err(SshError::OperationFailed(
                "configured and running SSH state did not converge".into(),
            ));
        }
        Ok(status)
    }

    async fn last_result(&self) -> Option<SshResult> {
        let bytes = tokio::fs::read(&self.result).await.ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    async fn run(&self, args: &[&str]) -> Result<std::process::Output, SshError> {
        tokio::time::timeout(
            Duration::from_secs(50),
            Command::new(&self.command)
                .args(args)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| {
            SshError::Unavailable(
                "systemd operation timed out; check actual SSH state before retrying".into(),
            )
        })?
        .map_err(|e| SshError::Unavailable(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disable_confirmation_is_required_before_running_any_command() {
        let service = SshService {
            command: "/nonexistent/systemctl".into(),
            ..Default::default()
        };
        assert!(matches!(
            service
                .set(SetSsh {
                    enabled: false,
                    confirm_disable: false
                })
                .await,
            Err(SshError::ConfirmationRequired)
        ));
    }

    #[tokio::test]
    async fn unavailable_systemd_does_not_report_success() {
        let service = SshService {
            command: "/nonexistent/systemctl".into(),
            ..Default::default()
        };
        assert!(matches!(
            service.status().await,
            Err(SshError::Unavailable(_))
        ));
        assert!(matches!(
            service
                .set(SetSsh {
                    enabled: true,
                    confirm_disable: false
                })
                .await,
            Err(SshError::Unavailable(_))
        ));
    }
}
