use std::path::PathBuf;

use crate::services::{sendspin::SendSpinService, settings::SettingsService, ssh::SshService};

#[derive(Clone)]
pub struct AppState {
    pub sendspin_service: SendSpinService,
    pub settings: Option<SettingsService>,
    pub ssh: SshService,
    pub updates: Option<crate::services::updates::UpdateService>,
}

impl AppState {
    pub fn new(sendspin_socket: PathBuf, sendspin_config_file: PathBuf) -> Self {
        AppState {
            sendspin_service: SendSpinService::new(sendspin_socket, sendspin_config_file),
            settings: None,
            ssh: SshService::default(),
            updates: None,
        }
    }
}
