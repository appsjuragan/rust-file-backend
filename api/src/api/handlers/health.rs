use crate::AppState;
use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
use serde::Serialize;
use utoipa::ToSchema;

#[derive(Serialize, ToSchema)]
pub struct HealthResponse {
    pub status: String,
    pub database: String,
    pub storage: String,
}

#[utoipa::path(
    get,
    path = "/health",
    responses(
        (status = 200, description = "System health status", body = HealthResponse),
        (status = 503, description = "System degraded")
    ),
    tag = "system"
)]
pub async fn health_check(State(state): State<AppState>) -> impl IntoResponse {
    let db_ok = state.db.ping().await.is_ok();
    let db_status = if db_ok { "connected" } else { "disconnected" };

    let storage_ok = state.storage.file_exists("health-check").await.is_ok();
    let storage_status = if storage_ok {
        "connected"
    } else {
        "disconnected"
    };

    let status_code = if db_ok && storage_ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    (
        status_code,
        Json(HealthResponse {
            status: if db_ok && storage_ok { "ok" } else { "degraded" }.to_string(),
            database: db_status.to_string(),
            storage: storage_status.to_string(),
        }),
    )
}
#[utoipa::path(
    get,
    path = "/system/validation-rules",
    responses(
        (status = 200, description = "System validation rules", body = ValidationRules)
    ),
    tag = "system"
)]
pub async fn get_validation_rules(
    State(state): State<AppState>,
) -> Result<Json<crate::utils::validation::ValidationRules>, crate::api::error::AppError> {
    let rules = crate::utils::validation::ValidationRules::load(
        &state.db,
        state.config.max_file_size,
        state.config.chunk_size,
    )
    .await
    .map_err(|e| crate::api::error::AppError::Internal(e.to_string()))?;

    Ok(Json(rules))
}
