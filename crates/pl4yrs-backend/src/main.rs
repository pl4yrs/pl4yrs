mod api;
mod config;
mod services;
#[cfg(test)]
mod test_support;

use crate::api::state;
use crate::config::BackendConfig;
use crate::services::sendspin;
use crate::services::updater::{self, ReleaseChannel, UpdaterService};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use tracing::{debug, info};
use tracing_subscriber::prelude::*;

const DEFAULT_HTTP_PORT: u16 = 4243;

#[derive(Parser, Debug)]
#[command(
    name = "pl4yrs-backend",
    version,
    about = "pl4y.rs backend and API service"
)]
struct Args {
    #[command(subcommand)]
    command: Option<BackendCommand>,
    #[arg(long, env = "PL4YRS_STATE_DIR", default_value = services::update_worker::DEFAULT_STATE_DIR)]
    state_dir: PathBuf,
    /// TCP port for the HTTP API and web UI
    #[arg(short, long, env = "PL4YRS_BACKEND_PORT", default_value_t = DEFAULT_HTTP_PORT)]
    port: u16,
    /// Sendspin CLI Config File
    #[arg(long, env = "SENDSPIN_CONFIG_FILE", default_value = sendspin::DEFAULT_SENDSPIN_CONFIG_FILE)]
    sendspin_config_file: Option<PathBuf>,
    /// Sendspin CLI control sock
    #[arg(long, env = "SENDSPIN_SOCK", default_value = sendspin::DEFAULT_SENDSPIN_SOCK)]
    sendspin_sock: Option<PathBuf>,
    /// GitHub repository polled for system updates
    #[arg(long, env = "PL4YRS_UPDATE_REPO", default_value = updater::DEFAULT_UPDATE_REPO)]
    update_repo: String,
    /// Path to the system build info carrying the running version
    #[arg(long, env = "PL4YRS_SYSTEM_BUILD_INFO", default_value = updater::DEFAULT_BUILD_INFO_PATH)]
    update_build_info: PathBuf,
    /// Backend configuration file
    #[arg(long, env = "PL4YRS_BACKEND_CONFIG", default_value = config::DEFAULT_CONFIG_PATH)]
    config: PathBuf,
    #[arg(long, env = "PL4YRS_RUNTIME_CONFIG", default_value = services::settings::DEFAULT_RUNTIME_CONFIG)]
    runtime_config: PathBuf,
    /// Release channel used for update checks.
    #[arg(long, env = "PL4YRS_UPDATE_CHANNEL", value_enum)]
    update_channel: Option<ReleaseChannel>,
    /// Update check interval in seconds
    #[arg(long, env = "PL4YRS_UPDATE_INTERVAL_SECS", default_value_t = updater::DEFAULT_INTERVAL_SECS)]
    update_interval_secs: u64,
    /// Delay before the first update check in seconds
    #[arg(long, env = "PL4YRS_UPDATE_INITIAL_DELAY_SECS", default_value_t = updater::DEFAULT_INITIAL_DELAY_SECS)]
    update_initial_delay_secs: u64,
}

#[derive(Debug, Subcommand)]
enum BackendCommand {
    UpdateWorker,
}

#[tokio::main]
pub async fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer().with_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "pl4yrs_backend=info,axum=info,tower_http=info".into()),
            ),
        )
        .init();

    debug!("Parsing cmdline arguments");
    let args = Args::parse();
    if matches!(args.command, Some(BackendCommand::UpdateWorker)) {
        return services::update_worker::run(&args.state_dir).await;
    }

    let backend_config = BackendConfig::load(&args.config);
    let settings = services::settings::SettingsService::new(
        args.runtime_config,
        &backend_config,
        args.update_channel,
    );
    let update_channel = ReleaseChannel::from(settings.snapshot().update.channel);
    info!(channel = %update_channel, config = %args.config.display(), "update channel configured");

    let mut state = state::AppState::new(
        args.sendspin_sock.unwrap(),
        args.sendspin_config_file.unwrap(),
    );
    state.settings = Some(settings.clone());
    let updates = services::updates::UpdateService::new(
        args.update_repo.clone(),
        args.update_build_info.clone(),
        args.state_dir,
        settings.clone(),
        state.sendspin_service.clone(),
    )?;
    state.updates = Some(updates.clone());
    updates.start();
    state.sendspin_service.start_polling();
    UpdaterService::new(
        args.update_repo,
        args.update_build_info,
        update_channel,
        std::time::Duration::from_secs(args.update_interval_secs),
        std::time::Duration::from_secs(args.update_initial_delay_secs),
    )
    .with_settings(settings)
    .with_updates(updates)
    .start_polling();
    run_app(state, args.port).await?;
    Ok(())
}

async fn run_app(state: state::AppState, port: u16) -> Result<()> {
    let app = api::router::get_router(state);

    let listen_addr = format!("0.0.0.0:{}", port);
    let listener = tokio::net::TcpListener::bind(&listen_addr)
        .await
        .with_context(|| format!("Failed to bind to port {}", port))?;
    info!(listen_addr, port, "http api listening");
    axum::serve(listener, app)
        .await
        .with_context(|| "Failed to run axum server")?;
    Ok(())
}

/// Resolve the effective update channel: CLI flag or environment variable
/// first, then the configuration file, finally the production-safe fallback.
#[cfg(test)]
fn resolve_channel(cli: Option<ReleaseChannel>, config: &BackendConfig) -> ReleaseChannel {
    cli.or(config.update.channel)
        .unwrap_or(ReleaseChannel::Stable)
}

#[cfg(test)]
mod channel_tests {
    use super::*;

    fn config_with(channel: ReleaseChannel) -> BackendConfig {
        BackendConfig {
            update: config::UpdateConfig {
                channel: Some(channel),
                ..Default::default()
            },
        }
    }

    #[test]
    fn cli_wins_over_config() {
        let config = config_with(ReleaseChannel::Stable);
        assert_eq!(
            resolve_channel(Some(ReleaseChannel::Prerelease), &config),
            ReleaseChannel::Prerelease
        );
    }

    #[test]
    fn config_applies_without_cli() {
        let config = config_with(ReleaseChannel::Prerelease);
        assert_eq!(resolve_channel(None, &config), ReleaseChannel::Prerelease);
    }

    #[test]
    fn fallback_is_stable() {
        assert_eq!(
            resolve_channel(None, &BackendConfig::default()),
            ReleaseChannel::Stable
        );
    }
}
