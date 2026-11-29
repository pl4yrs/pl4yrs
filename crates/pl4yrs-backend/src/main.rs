mod api;
mod services;
#[cfg(test)]
mod test_support;

use crate::api::state;
use crate::services::sendspin;
use crate::services::updater::{self, ReleaseChannel, UpdaterService};
use anyhow::{Context, Result};
use clap::Parser;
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
    /// Release channel used for update checks
    #[arg(
        long,
        env = "PL4YRS_UPDATE_CHANNEL",
        value_enum,
        default_value_t = ReleaseChannel::Prerelease
    )]
    update_channel: ReleaseChannel,
    /// Update check interval in seconds
    #[arg(long, env = "PL4YRS_UPDATE_INTERVAL_SECS", default_value_t = updater::DEFAULT_INTERVAL_SECS)]
    update_interval_secs: u64,
    /// Delay before the first update check in seconds
    #[arg(long, env = "PL4YRS_UPDATE_INITIAL_DELAY_SECS", default_value_t = updater::DEFAULT_INITIAL_DELAY_SECS)]
    update_initial_delay_secs: u64,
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

    let state = state::AppState::new(
        args.sendspin_sock.unwrap(),
        args.sendspin_config_file.unwrap(),
    );
    state.sendspin_service.start_polling();
    UpdaterService::new(
        args.update_repo,
        args.update_build_info,
        args.update_channel,
        std::time::Duration::from_secs(args.update_interval_secs),
        std::time::Duration::from_secs(args.update_initial_delay_secs),
    )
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
