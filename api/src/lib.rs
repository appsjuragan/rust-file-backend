pub mod api;
pub mod config;
pub mod entities;
pub mod infrastructure;
pub mod models;
pub mod services;
pub mod utils;

use crate::config::SecurityConfig;
use crate::services::file_service::FileService;
use crate::services::scanner::VirusScanner;
use crate::services::storage::StorageService;
use api::handlers::captcha::{CaptchaChallenge, CooldownEntry};
use axum::{
    Router,
    middleware::{from_fn, from_fn_with_state},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use sea_orm::DatabaseConnection;
use std::sync::Arc;
use tower_http::cors::{Any, CorsLayer};
use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

#[derive(OpenApi)]
#[openapi(
    paths(
        api::handlers::auth::register,
        api::handlers::auth::login,
        api::handlers::device_auth::initiate_device_auth,
        api::handlers::device_auth::confirm_device_auth,
        api::handlers::device_auth::poll_device_token,
        api::handlers::captcha::generate_captcha,
        api::handlers::files::upload::upload_file,
        api::handlers::files::upload::pre_check_dedup,
        api::handlers::files::upload::link_file,
        api::handlers::files::download::download_file,
        api::handlers::files::download::get_thumbnail,
        api::handlers::files::delta::get_delta,
        api::handlers::files::list::list_files,
        api::handlers::files::manage::create_folder,
        api::handlers::files::manage::delete_item,
        api::handlers::files::manage::rename_item,
        api::handlers::files::manage::restore_item,
        api::handlers::files::list::get_folder_path,
        api::handlers::files::manage::toggle_favorite,
        api::handlers::files::archive::get_zip_contents,
        api::handlers::files::bulk::bulk_delete,
        api::handlers::files::bulk::bulk_move,
        api::handlers::files::bulk::bulk_copy,
        api::handlers::files::bulk::bulk_download,
        api::handlers::files::bulk::get_archive_status,
        api::handlers::files::download::generate_download_ticket,
        api::handlers::files::download::download_file_with_ticket,
        api::handlers::files::list::folder_tree,
        api::handlers::files::list::get_folder_stats,
        api::handlers::files::manage::empty_trash,
        api::handlers::user_settings::get_settings,
        api::handlers::user_settings::update_settings,
        api::handlers::user_settings::set_lock_passphrase,
        api::handlers::admin::tier::update_tier_settings,
        api::handlers::admin::tier::update_user_tier,
        api::handlers::files::manage::lock_item,
        api::handlers::files::manage::unlock_item,
        api::handlers::health::get_validation_rules,
        api::handlers::health::health_check,
        api::handlers::users::get_profile,
        api::handlers::users::update_profile,
        api::handlers::users::upload_avatar,
        api::handlers::users::get_avatar,
        api::handlers::users::get_user_facts,
        api::handlers::upload::init_upload_handler,
        api::handlers::upload::upload_chunk_handler,
        api::handlers::upload::complete_upload_handler,
        api::handlers::upload::abort_upload_handler,
        api::handlers::shares::create_share,
        api::handlers::shares::list_shares,
        api::handlers::shares::revoke_share,
        api::handlers::shares::get_share_logs,
        api::handlers::shares::get_public_share,
        api::handlers::shares::verify_share_password,
        api::handlers::shares::download_shared_file,
        api::handlers::shares::get_public_share_thumbnail,
    ),
    components(
        schemas(
            api::handlers::auth::AuthRequest,
            api::handlers::auth::AuthResponse,
            api::handlers::device_auth::DeviceCodeResponse,
            api::handlers::device_auth::ConfirmDeviceRequest,
            api::handlers::device_auth::ConfirmDeviceResponse,
            api::handlers::device_auth::PollTokenResponse,
            api::handlers::captcha::CaptchaResponse,
            api::handlers::files::UploadResponse,
            api::handlers::files::PreCheckRequest,
            api::handlers::files::PreCheckResponse,
            api::handlers::files::FileMetadataResponse,
            api::handlers::files::CreateFolderRequest,
            api::handlers::files::RenameRequest,
            api::handlers::files::BulkDeleteRequest,
            api::handlers::files::LinkFileRequest,
            api::handlers::files::ZipEntry,
            api::handlers::files::BulkDeleteResponse,
            api::handlers::files::BulkMoveRequest,
            api::handlers::files::BulkMoveResponse,
            api::handlers::files::BulkCopyResponse,
            api::handlers::files::BulkDownloadRequest,
            api::handlers::files::BulkDownloadResponse,
            api::handlers::files::ArchiveStatusResponse,
            api::handlers::files::FolderTreeEntry,
            api::handlers::files::list::FolderStatsResponse,
            api::handlers::user_settings::UserSettingsResponse,
            api::handlers::user_settings::UpdateUserSettingsRequest,
            api::handlers::user_settings::SetLockPassphraseRequest,
            api::handlers::admin::tier::UpdateTierSettingsRequest,
            api::handlers::admin::tier::UpdateUserTierRequest,
            api::handlers::files::LockUnlockRequest,
            api::handlers::health::HealthResponse,
            crate::utils::validation::ValidationRules,
            api::handlers::users::UserProfileResponse,
            api::handlers::users::UpdateProfileRequest,
            api::handlers::users::AvatarResponse,
            crate::services::upload_service::InitUploadRequest,
            crate::services::upload_service::InitUploadResponse,
            crate::services::upload_service::UploadPartResponse,
            crate::services::upload_service::CompleteUploadRequest,
            crate::services::upload_service::FileResponse,
            api::handlers::shares::CreateShareRequest,
            api::handlers::shares::ShareResponse,
            api::handlers::shares::ShareAccessLogResponse,
            api::handlers::shares::PublicShareInfoResponse,
            api::handlers::shares::VerifySharePasswordRequest,
            api::handlers::shares::VerifySharePasswordResponse,
        )
    ),
    tags(
        (name = "auth", description = "Authentication endpoints"),
        (name = "files", description = "File management endpoints"),
        (name = "users", description = "User profile endpoints"),
        (name = "settings", description = "User preferences endpoints"),
        (name = "system", description = "System health and status"),
        (name = "shares", description = "File sharing endpoints")
    )
)]
pub struct ApiDoc;

/// Metadata associated with a short-lived download ticket.
#[derive(Clone, Debug)]
pub struct DownloadTicket {
    pub file_id: String,
    pub user_id: String,
    pub expires_at: DateTime<Utc>,
    pub bandwidth_limit: Option<i64>,
    pub is_archive: bool,
}

#[derive(Clone)]
pub struct AppState {
    pub db: DatabaseConnection,
    pub storage: Arc<dyn StorageService>,
    pub scanner: Arc<dyn VirusScanner>,
    pub file_service: Arc<FileService>,
    pub upload_service: Arc<crate::services::upload_service::UploadService>,
    pub config: SecurityConfig,
    pub download_tickets: Arc<DashMap<String, DownloadTicket>>,
    pub captchas: Arc<DashMap<String, CaptchaChallenge>>,
    pub cooldowns: Arc<DashMap<String, CooldownEntry>>,
    /// In-memory OTP device-auth sessions for desktop sync client (keyed by device_code)
    pub device_auth_sessions: Arc<DashMap<String, crate::entities::device_auth::DeviceAuthSession>>,
}

pub fn create_app(state: AppState) -> Router {
    let auth_middleware = from_fn_with_state(state.clone(), api::middleware::auth::auth_middleware);

    // Public routes
    let public_routes = Router::new()
        .route(
            "/users/avatar/:user_id",
            get(api::handlers::users::get_avatar),
        )
        .route("/health", get(api::handlers::health::health_check))
        .route(
            "/system/validation-rules",
            get(api::handlers::health::get_validation_rules),
        )
        .route("/captcha", get(api::handlers::captcha::generate_captcha))
        .route("/register", post(api::handlers::auth::register))
        .route("/login", post(api::handlers::auth::login))
        // Device auth (OTP) — public: initiate + poll
        .route(
            "/auth/device",
            post(api::handlers::device_auth::initiate_device_auth),
        )
        .route(
            "/auth/device/token",
            get(api::handlers::device_auth::poll_device_token),
        )
        .route("/auth/oidc/login", get(api::handlers::auth::login_oidc))
        .route(
            "/auth/oidc/callback",
            get(api::handlers::auth::callback_oidc),
        )
        .route(
            "/download/:ticket",
            get(api::handlers::files::download_file_with_ticket)
                .post(api::handlers::files::download_file_with_ticket),
        )
        .route(
            "/share/:token",
            get(api::handlers::shares::get_public_share),
        )
        .route(
            "/share/:token/verify",
            post(api::handlers::shares::verify_share_password),
        )
        .route(
            "/share/:token/list",
            get(api::handlers::shares::list_shared_folder),
        )
        .route(
            "/share/:token/download",
            get(api::handlers::shares::download_shared_file),
        )
        .route(
            "/share/:token/thumbnail",
            get(api::handlers::shares::get_public_share_thumbnail),
        );

    // Protected routes
    let protected_routes = Router::new()
        .route("/pre-check", post(api::handlers::files::pre_check_dedup))
        .route("/files/link", post(api::handlers::files::link_file))
        .route(
            "/upload",
            post(api::handlers::files::upload_file).layer(axum::extract::DefaultBodyLimit::max(
                state.config.max_file_size + 10 * 1024 * 1024,
            )),
        )
        .route(
            "/files/upload/sessions",
            get(api::handlers::upload::list_pending_sessions_handler),
        )
        .route(
            "/files/upload/init",
            post(api::handlers::upload::init_upload_handler),
        )
        .route(
            "/files/upload/:upload_id/chunk/:part_number",
            axum::routing::put(api::handlers::upload::upload_chunk_handler),
        )
        .route(
            "/files/upload/:upload_id/complete",
            post(api::handlers::upload::complete_upload_handler),
        )
        .route(
            "/files/upload/:upload_id",
            axum::routing::delete(api::handlers::upload::abort_upload_handler),
        )
        .route(
            "/files/:id",
            get(api::handlers::files::download_file).delete(api::handlers::files::delete_item),
        )
        .route(
            "/files/:id/thumbnail",
            get(api::handlers::files::get_thumbnail),
        )
        .route(
            "/files/:id/favorite",
            post(api::handlers::files::toggle_favorite),
        )
        .route(
            "/files/:id/ticket",
            post(api::handlers::files::generate_download_ticket),
        )
        .route("/files/:id/lock", post(api::handlers::files::lock_item))
        .route(
            "/files/:id/unlock",
            post(api::handlers::files::unlock_item),
        )
        .route(
            "/files/:id/rename",
            axum::routing::put(api::handlers::files::rename_item),
        )
        .route(
            "/files/:id/restore",
            post(api::handlers::files::restore_item),
        )
        .route(
            "/files/:id/path",
            get(api::handlers::files::get_folder_path),
        )
        .route(
            "/files/:id/stats",
            get(api::handlers::files::get_folder_stats),
        )
        .route(
            "/trash/:id/empty",
            axum::routing::delete(api::handlers::files::empty_trash),
        )
        .route(
            "/files/:id/zip-contents",
            get(api::handlers::files::get_zip_contents),
        )
        .route("/files/delta", get(api::handlers::files::get_delta))
        .route("/files", get(api::handlers::files::list_files))
        .route("/folders", post(api::handlers::files::create_folder))
        .route("/folders/tree", get(api::handlers::files::folder_tree))
        .route(
            "/files/bulk-delete",
            post(api::handlers::files::bulk_delete),
        )
        .route("/files/bulk-move", post(api::handlers::files::bulk_move))
        .route("/files/bulk-copy", post(api::handlers::files::bulk_copy))
        .route(
            "/files/bulk-download",
            post(api::handlers::files::bulk_download),
        )
        .route(
            "/files/archive/:id/status",
            get(api::handlers::files::get_archive_status),
        )
        .route(
            "/settings",
            get(api::handlers::user_settings::get_settings)
                .put(api::handlers::user_settings::update_settings),
        )
        .route(
            "/settings/lock-passphrase",
            post(api::handlers::user_settings::set_lock_passphrase),
        )
        .route(
            "/users/me",
            get(api::handlers::users::get_profile).put(api::handlers::users::update_profile),
        )
        .route(
            "/users/me/avatar",
            post(api::handlers::users::upload_avatar),
        )
        .route("/users/me/facts", get(api::handlers::users::get_user_facts))
        .route(
            "/users/me/groups",
            get(api::handlers::users::list_my_groups),
        )
        .route(
            "/shares",
            get(api::handlers::shares::list_shares).post(api::handlers::shares::create_share),
        )
        .route(
            "/shares/incoming",
            get(api::handlers::shares::list_incoming_shares),
        )
        .route(
            "/shares/users/search",
            get(api::handlers::shares::search_users_for_sharing),
        )
        .route(
            "/shares/:id",
            axum::routing::delete(api::handlers::shares::revoke_share),
        )
        .route(
            "/shares/:id/logs",
            get(api::handlers::shares::get_share_logs),
        )
        // Device auth confirm (requires JWT — web user approves the OTP)
        .route(
            "/auth/device/confirm",
            post(api::handlers::device_auth::confirm_device_auth),
        )
        .route(
            "/admin/groups",
            get(api::handlers::admin_groups::list_groups)
                .post(api::handlers::admin_groups::create_group),
        )
        .route(
            "/admin/groups/:id",
            axum::routing::delete(api::handlers::admin_groups::delete_group),
        )
        .route(
            "/admin/groups/:group_id/users/:user_id",
            post(api::handlers::admin_groups::add_user_to_group)
                .delete(api::handlers::admin_groups::remove_user_from_group),
        )
        .route(
            "/admin/groups/:id/users",
            get(api::handlers::admin_groups::list_group_members),
        )
        .route(
            "/admin/users/search",
            get(api::handlers::admin_groups::search_users),
        )
        .route(
            "/admin/cache-settings",
            get(api::handlers::admin_cache_settings::get_cache_settings)
                .put(api::handlers::admin_cache_settings::update_global_cache_ttl),
        )
        .route(
            "/admin/cache-settings/groups/:group_id",
            axum::routing::put(api::handlers::admin_cache_settings::set_group_cache_ttl)
                .delete(api::handlers::admin_cache_settings::delete_group_cache_override),
        )
        .route("/admin/tiers", axum::routing::put(api::handlers::admin::tier::update_tier_settings))
        .route("/admin/users/:id/tier", axum::routing::put(api::handlers::admin::tier::update_user_tier))
        .layer(auth_middleware);

    // Configure CORS based on allowed_origins
    let cors_layer = if state.config.allowed_origins.contains(&"*".to_string()) {
        tracing::warn!(
            "CORS configured with wildcard (*) - this is insecure for production! \
             Set ALLOWED_ORIGINS environment variable to specific domains."
        );
        CorsLayer::new()
            .allow_origin(Any)
            .allow_methods(Any)
            .allow_headers(Any)
            .expose_headers(Any)
    } else {
        let origins: Vec<axum::http::HeaderValue> = state
            .config
            .allowed_origins
            .iter()
            .filter_map(|s| s.parse().ok())
            .collect();

        tracing::info!(
            "CORS configured for origins: {:?}",
            state.config.allowed_origins
        );

        CorsLayer::new()
            .allow_origin(origins)
            .allow_methods([
                axum::http::Method::GET,
                axum::http::Method::POST,
                axum::http::Method::PUT,
                axum::http::Method::DELETE,
                axum::http::Method::OPTIONS,
            ])
            .allow_headers([
                axum::http::header::AUTHORIZATION,
                axum::http::header::CONTENT_TYPE,
                axum::http::header::ACCEPT,
                axum::http::header::ORIGIN,
                axum::http::header::USER_AGENT,
                axum::http::header::CACHE_CONTROL,
                axum::http::header::PRAGMA,
                axum::http::header::IF_NONE_MATCH,
                axum::http::header::IF_MODIFIED_SINCE,
                axum::http::header::HeaderName::from_static("x-request-id"),
                axum::http::header::HeaderName::from_static("x-requested-with"),
            ])
            .expose_headers([
                axum::http::header::CONTENT_LENGTH,
                axum::http::header::CONTENT_TYPE,
                axum::http::header::CONTENT_DISPOSITION,
                axum::http::header::ETAG,
                axum::http::header::LAST_MODIFIED,
                axum::http::header::HeaderName::from_static("x-request-id"),
            ])
            .allow_credentials(true)
    };

    Router::new()
        .merge(SwaggerUi::new("/swagger-ui").url("/api-docs/openapi.json", ApiDoc::openapi()))
        .merge(public_routes)
        .merge(protected_routes)
        .layer(from_fn(api::middleware::metrics::metrics_middleware))
        .layer(from_fn(api::middleware::request_id::request_id_middleware))
        .layer(from_fn(api::middleware::security::security_headers))
        .layer(axum::extract::DefaultBodyLimit::max(
            state.config.max_file_size + 10 * 1024 * 1024,
        ))
        .layer(cors_layer)
        .with_state(state)
}
