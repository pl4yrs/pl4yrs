use super::{error::ApiResponseError, state::AppState};
use crate::services::{settings::SettingsError, ssh::SshError};
use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
};
use pl4yrs_api::{
    error::ApiErrorCode,
    system::{SetSsh, SettingsPatch, SshStatus, SystemSettings},
};

pub async fn settings(
    State(state): State<AppState>,
) -> Result<Json<SystemSettings>, ApiResponseError> {
    state
        .settings
        .as_ref()
        .map(|service| Json(service.snapshot()))
        .ok_or_else(|| {
            ApiResponseError::new(
                ApiErrorCode::SystemUnavailable,
                "system settings are not configured",
            )
        })
}

pub async fn patch_settings(
    State(state): State<AppState>,
    body: Result<Json<SettingsPatch>, JsonRejection>,
) -> Result<Json<SystemSettings>, ApiResponseError> {
    let Json(patch) = body.map_err(ApiResponseError::from)?;
    let settings = state.settings.ok_or_else(|| {
        ApiResponseError::new(
            ApiErrorCode::SystemUnavailable,
            "system settings are not configured",
        )
    })?;
    let _guard = if let Some(updates) = &state.updates {
        let guard = updates.mutation.lock().await;
        if patch.update.channel.is_some() {
            updates.channel_change_allowed().map_err(|error| {
                ApiResponseError::new(ApiErrorCode::Conflict, &error.to_string())
            })?;
        }
        Some(guard)
    } else {
        None
    };
    tokio::task::spawn_blocking(move || settings.patch(patch))
        .await
        .map_err(|_| {
            ApiResponseError::new(
                ApiErrorCode::SettingsPersistenceError,
                "settings worker failed",
            )
        })?
        .map(Json)
        .map_err(|error| {
            let code = match error {
                SettingsError::Pinned => ApiErrorCode::Conflict,
                SettingsError::InvalidInterval => ApiErrorCode::UnprocessableEntity,
                SettingsError::InvalidConfig(_) => ApiErrorCode::Conflict,
                SettingsError::Io(_) => ApiErrorCode::SettingsPersistenceError,
            };
            ApiResponseError::new(code, &error.to_string())
        })
}

pub async fn ssh(State(state): State<AppState>) -> Result<Json<SshStatus>, ApiResponseError> {
    state.ssh.status().await.map(Json).map_err(ssh_error)
}

pub async fn set_ssh(
    State(state): State<AppState>,
    body: Result<Json<SetSsh>, JsonRejection>,
) -> Result<Json<SshStatus>, ApiResponseError> {
    let Json(request) = body.map_err(ApiResponseError::from)?;
    state.ssh.set(request).await.map(Json).map_err(ssh_error)
}

fn ssh_error(error: SshError) -> ApiResponseError {
    let code = match error {
        SshError::ConfirmationRequired | SshError::ProvisioningRequired => ApiErrorCode::Conflict,
        SshError::Unavailable(_) => ApiErrorCode::SshUnavailable,
        SshError::OperationFailed(_) => ApiErrorCode::SshOperationFailed,
    };
    ApiResponseError::new(code, &error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::BackendConfig,
        services::{settings::SettingsService, updater::ReleaseChannel},
    };
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    fn app(dir: &tempfile::TempDir, pinned: Option<ReleaseChannel>) -> axum::Router {
        let mut state = AppState::new(dir.path().join("fake.sock"), dir.path().join("fake.conf"));
        state.settings = Some(SettingsService::new(
            dir.path().join("runtime.toml"),
            &BackendConfig::default(),
            pinned,
        ));
        crate::api::router::get_router(state)
    }

    #[tokio::test]
    async fn settings_routes_persist_and_report_effective_channel() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(&dir, None);
        let request = Request::patch("/system/settings").header("content-type", "application/json").body(Body::from(r#"{"update":{"channel":"prerelease","mode":"automatic","idle_reboot_minutes":30}}"#)).unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = app
            .oneshot(
                Request::get("/system/settings")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        let settings: SystemSettings = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            settings.update.channel,
            pl4yrs_api::system::UpdateChannel::Prerelease
        );
        assert_eq!(
            settings.update.mode,
            pl4yrs_api::system::UpdateMode::Automatic
        );
        assert!(dir.path().join("runtime.toml").exists());
    }

    #[tokio::test]
    async fn settings_reject_pinned_invalid_and_unknown_values() {
        let dir = tempfile::tempdir().unwrap();
        for (body, expected) in [
            (
                r#"{"update":{"channel":"prerelease"}}"#,
                StatusCode::CONFLICT,
            ),
            (
                r#"{"update":{"idle_reboot_minutes":0}}"#,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                r#"{"update":{"channel":"nightly"}}"#,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                r#"{"update":{"path":"/etc/passwd"}}"#,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            let request = Request::patch("/system/settings")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            assert_eq!(
                app(&dir, Some(ReleaseChannel::Stable))
                    .oneshot(request)
                    .await
                    .unwrap()
                    .status(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn ssh_disable_requires_confirmation_before_touching_system() {
        let dir = tempfile::tempdir().unwrap();
        let request = Request::put("/system/ssh")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"enabled":false}"#))
            .unwrap();
        assert_eq!(
            app(&dir, None).oneshot(request).await.unwrap().status(),
            StatusCode::CONFLICT
        );
    }
}
