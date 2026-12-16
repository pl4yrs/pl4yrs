use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCandidate {
    pub id: String,
    pub version: String,
    pub tag: String,
    pub asset_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateStage {
    Installing,
    RebootPending,
    Rebooting,
    VerifyingBoot,
    Completed,
    Failed,
    RolledBack,
    RecoveryRequired,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateOperation {
    pub id: String,
    pub stage: UpdateStage,
    pub version: Option<String>,
    pub progress: Option<f64>,
    pub error: Option<String>,
    pub automatic: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCapabilities {
    pub updates: bool,
    pub reboot: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UpdateStatus {
    #[serde(default)]
    pub capabilities: UpdateCapabilities,
    pub revision: u64,
    pub system: Option<String>,
    pub running_version: Option<String>,
    pub candidate: Option<UpdateCandidate>,
    pub checking: bool,
    pub check_error: Option<String>,
    pub operation: Option<UpdateOperation>,
    pub idle_reboot_remaining_secs: Option<u64>,
    pub reboot_blocked_reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InstallUpdate {
    pub candidate_id: String,
    pub confirm: bool,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RebootRequest {
    pub confirm: bool,
    #[serde(default)]
    pub force: bool,
}
