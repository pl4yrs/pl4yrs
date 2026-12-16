use super::{error::ApiResponseError, state::AppState};
use crate::services::updates::{UpdateFailure, UpdateService};
use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
    response::sse::{Event, KeepAlive, Sse},
};
use futures_core::Stream;
use pl4yrs_api::{
    error::ApiErrorCode,
    updates::{InstallUpdate, RebootRequest, UpdateOperation, UpdateStatus},
};
use std::{convert::Infallible, time::Duration};

fn service(state: &AppState) -> Result<UpdateService, ApiResponseError> {
    state.updates.clone().ok_or_else(|| {
        ApiResponseError::new(
            ApiErrorCode::SystemUnavailable,
            "system updates are not configured",
        )
    })
}

pub async fn status(State(state): State<AppState>) -> Result<Json<UpdateStatus>, ApiResponseError> {
    Ok(Json(service(&state)?.snapshot()))
}

pub async fn check(State(state): State<AppState>) -> Result<StatusCode, ApiResponseError> {
    let service = service(&state)?;
    if !service.snapshot().checking {
        tokio::spawn(async move {
            let _ = service.check().await;
        });
    }
    Ok(StatusCode::ACCEPTED)
}

pub async fn install(
    State(state): State<AppState>,
    body: Result<Json<InstallUpdate>, JsonRejection>,
) -> Result<(StatusCode, Json<UpdateOperation>), ApiResponseError> {
    let Json(request) = body.map_err(ApiResponseError::from)?;
    let operation = service(&state)?
        .install(request)
        .await
        .map_err(operation_error)?;
    Ok((StatusCode::ACCEPTED, Json(operation)))
}

pub async fn reboot(
    State(state): State<AppState>,
    body: Result<Json<RebootRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<UpdateOperation>), ApiResponseError> {
    let Json(request) = body.map_err(ApiResponseError::from)?;
    let operation = service(&state)?
        .reboot(request)
        .await
        .map_err(operation_error)?;
    Ok((StatusCode::ACCEPTED, Json(operation)))
}

pub async fn operation(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<UpdateOperation>, ApiResponseError> {
    let snapshot = service(&state)?.snapshot();
    snapshot
        .operation
        .filter(|operation| operation.id == id)
        .map(Json)
        .ok_or_else(|| {
            ApiResponseError::new(
                ApiErrorCode::NotFound,
                "operation is no longer retained; refresh the current update status",
            )
        })
}

pub async fn events(
    State(state): State<AppState>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>> + Send + 'static>, ApiResponseError> {
    let mut rx = service(&state)?.subscribe();
    let stream = async_stream::stream! {
        loop {
            let snapshot = rx.borrow_and_update().clone();
            yield Ok(Event::default().id(snapshot.revision.to_string()).json_data(snapshot).unwrap());
            if rx.changed().await.is_err() { break; }
        }
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

fn operation_error(error: anyhow::Error) -> ApiResponseError {
    let code = match error.downcast_ref::<UpdateFailure>() {
        Some(UpdateFailure::Conflict(_)) => ApiErrorCode::UpdateConflict,
        Some(UpdateFailure::StaleCandidate) => ApiErrorCode::StaleCandidate,
        Some(UpdateFailure::RecoveryRequired) => ApiErrorCode::UpdateRecoveryRequired,
        Some(UpdateFailure::Unavailable(_)) => ApiErrorCode::UpdateUnavailable,
        Some(UpdateFailure::WorkerFailure(_)) => ApiErrorCode::UpdateWorkerFailure,
        None if error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock) =>
        {
            ApiErrorCode::UpdateConflict
        }
        None => ApiErrorCode::UpdateUnavailable,
    };
    ApiResponseError::new(code, &format!("{error:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::BackendConfig,
        services::{
            settings::SettingsService,
            update_worker::{WorkerAction, WorkerRecord},
            updates::UpdateService,
        },
    };
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[tokio::test]
    async fn update_failures_have_distinct_machine_readable_codes() {
        use axum::{body::to_bytes, response::IntoResponse};
        use pl4yrs_api::error::ApiError;
        let cases = [
            (
                UpdateFailure::Conflict("busy"),
                ApiErrorCode::UpdateConflict,
                StatusCode::CONFLICT,
            ),
            (
                UpdateFailure::StaleCandidate,
                ApiErrorCode::StaleCandidate,
                StatusCode::CONFLICT,
            ),
            (
                UpdateFailure::RecoveryRequired,
                ApiErrorCode::UpdateRecoveryRequired,
                StatusCode::CONFLICT,
            ),
            (
                UpdateFailure::Unavailable("daemon down".into()),
                ApiErrorCode::UpdateUnavailable,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                UpdateFailure::WorkerFailure("ambiguous start".into()),
                ApiErrorCode::UpdateWorkerFailure,
                StatusCode::BAD_GATEWAY,
            ),
        ];
        for (failure, code, status) in cases {
            let response = operation_error(anyhow::Error::new(failure).context("request failed"))
                .into_response();
            assert_eq!(response.status(), status);
            let body: ApiError =
                serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap())
                    .unwrap();
            assert_eq!(body.code, code);
        }
        assert_eq!(
            operation_error(anyhow::anyhow!("unavailable remote metadata"))
                .into_response()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    fn managed_app(dir: &tempfile::TempDir, pending: bool) -> axum::Router {
        let settings = SettingsService::new(
            dir.path().join("runtime.toml"),
            &BackendConfig::default(),
            None,
        );
        let mut state = AppState::new(dir.path().join("fake.sock"), dir.path().join("fake.conf"));
        state.settings = Some(settings.clone());
        state.updates = Some(
            UpdateService::new(
                "pl4yrs/pl4yrs-os".into(),
                dir.path().join("build.json"),
                dir.path().to_owned(),
                settings,
                state.sendspin_service.clone(),
            )
            .unwrap(),
        );
        if pending {
            WorkerRecord {
                operation: UpdateOperation {
                    id: "pending".into(),
                    stage: pl4yrs_api::updates::UpdateStage::RebootPending,
                    version: Some("0.0.2".into()),
                    progress: Some(100.0),
                    error: None,
                    automatic: true,
                },
                system: Some("rpi-uboot-arm64".into()),
                action: WorkerAction::Install {
                    url: "fixture".into(),
                },
                boot_id: "fixture".into(),
                origin_group: "a".into(),
                target_group: Some("b".into()),
                target_hashes: None,
                started_at: 0,
                finished: true,
                force: false,
                player_socket: dir.path().join("player.sock"),
                reboot_safety_failures: 0,
                reboot_consent_epoch: None,
            }
            .save(dir.path())
            .unwrap();
        }
        crate::api::router::get_router(state)
    }

    #[tokio::test]
    async fn staged_update_blocks_channel_change_but_allows_disabling_automation() {
        let dir = tempfile::tempdir().unwrap();
        let app = managed_app(&dir, true);
        for (body, expected) in [
            (
                r#"{"update":{"channel":"prerelease"}}"#,
                StatusCode::CONFLICT,
            ),
            (r#"{"update":{"mode":"manual"}}"#, StatusCode::OK),
        ] {
            let request = Request::patch("/system/settings")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            assert_eq!(
                app.clone().oneshot(request).await.unwrap().status(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn install_and_reboot_guards_do_not_run_host_commands() {
        let dir = tempfile::tempdir().unwrap();
        let app = managed_app(&dir, false);
        for (route, body) in [
            (
                "/system/updates/install",
                r#"{"candidate_id":"missing","confirm":false}"#,
            ),
            (
                "/system/updates/install",
                r#"{"candidate_id":"missing","confirm":true,"force":true}"#,
            ),
            ("/system/reboot", r#"{"confirm":false}"#),
            ("/system/reboot", r#"{"confirm":true,"force":false}"#),
        ] {
            let request = Request::post(route)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            assert_eq!(
                app.clone().oneshot(request).await.unwrap().status(),
                StatusCode::CONFLICT
            );
        }
        assert!(!dir.path().join("operation.json").exists());
    }

    #[tokio::test]
    async fn update_stream_always_starts_with_authoritative_snapshot() {
        use http_body_util::BodyExt;
        let dir = tempfile::tempdir().unwrap();
        let app = managed_app(&dir, false);
        let response = app
            .clone()
            .oneshot(
                Request::get("/system/updates/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let frame = tokio::time::timeout(Duration::from_secs(1), body.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let text = String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap();
        assert!(text.contains("id: 0"));
        assert!(text.contains("\"revision\":0"));
        let missing = app
            .oneshot(
                Request::get("/system/updates/operations/missing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn older_or_non_appliance_state_reports_updates_unavailable() {
        let state = AppState::new("/fake.sock".into(), "/fake.conf".into());
        let response = crate::api::router::get_router(state)
            .oneshot(Request::get("/system/updates").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
