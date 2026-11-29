use crate::api::error::AppError;
use crate::entities::{prelude::*, *};
use crate::services::file_service::ensure_item_unlocked;
use crate::services::share_service::ShareService;
use crate::utils::auth::{
    AUTH_COOKIE_NAME, Claims, build_http_only_cookie, extract_bearer_or_cookie, validate_jwt,
};
use axum::{
    Extension,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Json, Response},
};
use chrono::Utc;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use uuid::Uuid;

#[utoipa::path(
    get,
    path = "/files/{id}",
    params(
        ("id" = String, Path, description = "User File ID")
    ),
    responses(
        (status = 200, description = "File download stream"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "File not found"),
        (status = 410, description = "File expired")
    ),
    security(
        ("jwt" = [])
    )
)]
pub async fn download_file(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
    Path(file_id): Path<String>,
) -> Result<Response, AppError> {
    // 1. Verify file ownership and existence
    let user_file_result = UserFiles::find_by_id(file_id.clone())
        .filter(user_files::Column::UserId.eq(&claims.sub))
        .filter(user_files::Column::DeletedAt.is_null())
        .one(&state.db)
        .await?;

    let user_file = if let Some(uf) = user_file_result {
        uf
    } else {
        // Not owner. Check if it's shared with this user and get effective permission.
        let permission = crate::services::share_service::ShareService::get_effective_permission(
            &state.db,
            &file_id,
            &claims.sub,
        )
        .await?;

        if let Some(perm) = permission {
            if perm == "view" {
                return Err(AppError::Forbidden(
                    "You only have view-only access to this file".to_string(),
                ));
            }
            UserFiles::find_by_id(file_id.clone())
                .filter(user_files::Column::DeletedAt.is_null())
                .one(&state.db)
                .await?
                .ok_or(AppError::NotFound("File not found".to_string()))?
        } else {
            return Err(AppError::NotFound(
                "File not found, access denied, or already deleted".to_string(),
            ));
        }
    };

    if user_file.is_folder {
        return Err(AppError::BadRequest("Cannot download a folder".to_string()));
    }

    ensure_item_unlocked(&state.db, &user_file).await?;

    let storage_file_id = user_file
        .storage_file_id
        .clone()
        .ok_or(AppError::NotFound("Storage file missing".to_string()))?;

    // 2. Check expiration
    if user_file
        .expires_at
        .is_some_and(|expires| Utc::now() > expires)
    {
        return Err(AppError::Gone("File has expired".to_string()));
    }

    // 3. Get storage file
    let storage_file = StorageFiles::find_by_id(storage_file_id)
        .one(&state.db)
        .await?
        .ok_or(AppError::NotFound("Storage file not found".to_string()))?;

    // 4. Security: Check Virus Scan Status
    if matches!(storage_file.scan_status.as_deref(), Some("infected")) {
        tracing::warn!("Blocked access to infected file: {}", file_id);
        return Err(AppError::Forbidden(format!(
            "File is infected with malware: {}",
            storage_file
                .scan_result
                .as_deref()
                .unwrap_or("unknown threat")
        )));
    }

    // 5. Generate presigned URL and redirect (no data through backend memory)
    let (content_type, content_disposition) =
        resolve_file_headers(&user_file.filename, &storage_file, false);

    let presigned_url = state
        .storage
        .generate_presigned_url_raw(
            &storage_file.s3_key,
            300, // 5 minutes
            &content_type,
            &content_disposition,
        )
        .await
        .map_err(|e| {
            tracing::error!("Failed to generate presigned URL: {}", e);
            AppError::Internal("Failed to generate download URL".to_string())
        })?;

    tracing::info!(
        "📎 Presigned redirect for file_id={} user={}",
        file_id,
        claims.sub
    );

    let url = url::Url::parse(&presigned_url).map_err(|e| {
        tracing::error!("Failed to parse presigned URL: {}", e);
        AppError::Internal("Failed to generate download URL".to_string())
    })?;

    // Extract path and query for X-Accel-Redirect
    // Should be /bucket/key?Signature=...
    let path = url.path();
    let query = url.query().unwrap_or("");
    let internal_redirect_uri = format!("/minio_protected{}?{}", path, query);

    tracing::info!(
        "📎 X-Accel-Redirect for file_id={} user={}",
        file_id,
        claims.sub
    );

    // Resolve effective cache TTL for this user (admin-configurable, per-group)
    let cache_ttl =
        crate::api::handlers::admin_cache_settings::resolve_cache_ttl(&state.db, &claims.sub).await;
    let cache_control = if cache_ttl == 0 {
        "private, no-store".to_string()
    } else {
        format!("private, max-age={}", cache_ttl)
    };

    // Resolve bandwidth limit from tier
    let quota =
        crate::services::tier_service::TierService::get_user_quota(&state.db, &claims.sub).await?;
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        // Nginx internal redirect
        .header("X-Accel-Redirect", internal_redirect_uri)
        // Content headers for the client
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_DISPOSITION, content_disposition)
        .header(header::CACHE_CONTROL, cache_control);

    if quota.bandwidth_limit_bps > 0 {
        builder = builder.header("X-Accel-Limit-Rate", quota.bandwidth_limit_bps.to_string());
    }

    Ok(builder.body(Body::empty()).unwrap())
}

#[utoipa::path(
    get,
    path = "/files/{id}/thumbnail",
    params(
        ("id" = String, Path, description = "User File ID")
    ),
    responses(
        (status = 200, description = "File thumbnail stream"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Thumbnail not found")
    ),
    security(
        ("jwt" = [])
    )
)]
pub async fn get_thumbnail(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
    Path(file_id): Path<String>,
) -> Result<Response, AppError> {
    // 1. Verify file ownership and existence
    let user_file_result = UserFiles::find_by_id(file_id.clone())
        .filter(user_files::Column::UserId.eq(&claims.sub))
        .filter(user_files::Column::DeletedAt.is_null())
        .one(&state.db)
        .await?;

    let user_file = if let Some(uf) = user_file_result {
        uf
    } else {
        // Not owner. Check if it's shared with this user.
        let is_shared = crate::services::share_service::ShareService::check_file_access(
            &state.db,
            &file_id,
            &claims.sub,
        )
        .await?;

        if is_shared {
            UserFiles::find_by_id(file_id.clone())
                .filter(user_files::Column::DeletedAt.is_null())
                .one(&state.db)
                .await?
                .ok_or(AppError::NotFound("File not found".to_string()))?
        } else {
            return Err(AppError::NotFound(
                "File not found or access denied".to_string(),
            ));
        }
    };

    if user_file.is_folder {
        return Err(AppError::BadRequest(
            "Cannot get thumbnail for a folder".to_string(),
        ));
    }

    ensure_item_unlocked(&state.db, &user_file).await?;

    let storage_file_id = user_file
        .storage_file_id
        .ok_or(AppError::NotFound("Storage file missing".to_string()))?;

    // 2. Get storage file
    let storage_file = StorageFiles::find_by_id(storage_file_id.clone())
        .one(&state.db)
        .await?
        .ok_or(AppError::NotFound("Storage file not found".to_string()))?;

    if !storage_file.has_thumbnail {
        return Err(AppError::NotFound(
            "Thumbnail not generated yet".to_string(),
        ));
    }

    // 3. Generate presigned URL for proxy
    let thumbnail_key = format!("thumbnails/{}.webp", storage_file_id);
    let presigned_url = state
        .storage
        .generate_presigned_url_raw(
            &thumbnail_key,
            43200, // 12 hours
            "image/webp",
            "inline",
        )
        .await
        .map_err(|e| {
            tracing::error!("Failed to generate presigned URL for thumbnail: {}", e);
            AppError::Internal("Failed to generate thumbnail URL".to_string())
        })?;

    let url = url::Url::parse(&presigned_url).map_err(|e| {
        tracing::error!("Failed to parse presigned URL: {}", e);
        AppError::Internal("Failed to generate thumbnail URL".to_string())
    })?;

    let path = url.path();
    let query = url.query().unwrap_or("");
    let internal_redirect_uri = format!("/minio_protected{}?{}", path, query);

    // Resolve effective cache TTL for this user (admin-configurable, per-group)
    let cache_ttl =
        crate::api::handlers::admin_cache_settings::resolve_cache_ttl(&state.db, &claims.sub).await;
    let cache_control = if cache_ttl == 0 {
        "private, no-store".to_string()
    } else {
        format!("public, max-age={}", cache_ttl)
    };

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("X-Accel-Redirect", internal_redirect_uri)
        .header(axum::http::header::CONTENT_TYPE, "image/webp")
        .header(axum::http::header::CACHE_CONTROL, cache_control)
        .body(Body::empty())
        .unwrap())
}

#[utoipa::path(
    post,
    path = "/files/{id}/ticket",
    params(
        ("id" = String, Path, description = "File ID")
    ),
    responses(
        (status = 200, description = "Ticket generated"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "File not found")
    ),
    security(
        ("jwt" = [])
    )
)]
pub async fn generate_download_ticket(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
    headers: HeaderMap,
    Path(file_id): Path<String>,
) -> Result<Response, AppError> {
    // 1. Verify file ownership or download-permitted share access
    let user_file_result = UserFiles::find_by_id(file_id.clone())
        .filter(user_files::Column::UserId.eq(&claims.sub))
        .filter(user_files::Column::DeletedAt.is_null())
        .one(&state.db)
        .await?;

    let user_file = if let Some(uf) = user_file_result {
        uf
    } else {
        let perm = ShareService::get_effective_permission(&state.db, &file_id, &claims.sub).await?;

        match perm.as_deref() {
            Some("download") => UserFiles::find_by_id(file_id.clone())
                .filter(user_files::Column::DeletedAt.is_null())
                .one(&state.db)
                .await?
                .ok_or(AppError::NotFound("File not found".to_string()))?,
            Some(_) => {
                return Err(AppError::Forbidden(
                    "Download ticket is not permitted for view-only shares".to_string(),
                ));
            }
            None => {
                return Err(AppError::NotFound(
                    "File not found or access denied".to_string(),
                ));
            }
        }
    };

    if user_file.is_folder {
        return Err(AppError::BadRequest(
            "Cannot generate download ticket for a folder".to_string(),
        ));
    }

    ensure_item_unlocked(&state.db, &user_file).await?;

    if user_file
        .expires_at
        .is_some_and(|expires| Utc::now() > expires)
    {
        return Err(AppError::Gone("File has expired".to_string()));
    }

    let storage_file_id = user_file
        .storage_file_id
        .clone()
        .ok_or(AppError::NotFound("Storage file missing".to_string()))?;

    let storage_file = StorageFiles::find_by_id(storage_file_id)
        .one(&state.db)
        .await?
        .ok_or(AppError::NotFound("Storage file not found".to_string()))?;

    if matches!(storage_file.scan_status.as_deref(), Some("infected")) {
        return Err(AppError::Forbidden(format!(
            "File is infected with malware: {}",
            storage_file
                .scan_result
                .as_deref()
                .unwrap_or("unknown threat")
        )));
    }

    let (_content_type, _content_disposition) =
        resolve_file_headers(&user_file.filename, &storage_file, false);

    // Short-lived (5 min), user-bound ticket
    let ticket = Uuid::new_v4().to_string();
    let expiry = Utc::now() + chrono::Duration::minutes(5);

    let quota =
        crate::services::tier_service::TierService::get_user_quota(&state.db, &claims.sub).await?;
    let bandwidth_limit = if quota.bandwidth_limit_bps > 0 {
        Some(quota.bandwidth_limit_bps)
    } else {
        None
    };

    state.download_tickets.insert(
        ticket.clone(),
        crate::DownloadTicket {
            file_id: file_id.clone(),
            user_id: claims.sub.clone(),
            expires_at: expiry,
            bandwidth_limit,
            is_archive: false,
        },
    );

    let public_url = format!("/api/download/{}", ticket);

    tracing::info!(
        "Ticket generated for file_id={} user={}",
        file_id,
        claims.sub
    );

    let mut response = Json(serde_json::json!({
        "ticket": ticket,
        "url": public_url,
        "expires_at": expiry
    }))
    .into_response();

    if let Some(raw_token) = extract_bearer_or_cookie(&headers, None, AUTH_COOKIE_NAME)
        && let Ok(cookie_val) =
            build_http_only_cookie(AUTH_COOKIE_NAME, &raw_token, 86400, Some(&headers)).parse()
    {
        response
            .headers_mut()
            .append(header::SET_COOKIE, cookie_val);
    }

    Ok(response)
}

#[utoipa::path(
    get,
    path = "/download/{ticket}",
    params(
        ("ticket" = String, Path, description = "Download Ticket")
    ),
    responses(
        (status = 200, description = "File stream"),
        (status = 403, description = "Invalid/Expired ticket")
    )
)]
pub async fn download_file_with_ticket(
    State(state): State<crate::AppState>,
    method: Method,
    headers: HeaderMap,
    Path(ticket): Path<String>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Response, AppError> {
    let raw_token = extract_bearer_or_cookie(
        &headers,
        query.get("token").map(|s| s.as_str()),
        AUTH_COOKIE_NAME,
    )
    .ok_or_else(|| {
        AppError::Unauthorized("Authentication required to redeem download ticket".to_string())
    })?;

    let claims = validate_jwt(&raw_token, &state.config.jwt_secret).map_err(|_| {
        AppError::Unauthorized("Invalid or expired authentication token".to_string())
    })?;

    let ticket_data = {
        let Some(entry) = state.download_tickets.get(&ticket) else {
            return Err(AppError::Forbidden("Invalid ticket".to_string()));
        };
        entry.value().clone()
    };

    if ticket_data.expires_at < Utc::now() {
        state.download_tickets.remove(&ticket);
        return Err(AppError::Forbidden("Ticket expired".to_string()));
    }

    if ticket_data.user_id != claims.sub {
        return Err(AppError::Forbidden(
            "Ticket does not belong to current user".to_string(),
        ));
    }

    let force_download = query.contains_key("download") || query.contains_key("dl");
    let has_range = headers.contains_key(header::RANGE);
    let single_use = !has_range
        || force_download
        || method == Method::POST
        || ticket_data.is_archive
        || ticket_data.file_id.starts_with("archive_");

    if ticket_data.is_archive || ticket_data.file_id.starts_with("archive_") {
        let archive_id = ticket_data
            .file_id
            .trim_start_matches("archive_")
            .to_string();
        let archive = crate::entities::download_archives::Entity::find_by_id(archive_id)
            .one(&state.db)
            .await?
            .ok_or(AppError::NotFound(
                "Archive not found or deleted".to_string(),
            ))?;

        if archive.user_id != claims.sub {
            return Err(AppError::Forbidden("Archive access denied".to_string()));
        }

        if Utc::now() > archive.expires_at {
            return Err(AppError::Gone("Archive has expired".to_string()));
        }

        let s3_key = archive
            .s3_key
            .as_ref()
            .ok_or(AppError::NotFound("Archive not ready".to_string()))?;

        let content_type = "application/zip".to_string();
        let encoded_filename = utf8_percent_encode(&archive.filename, NON_ALPHANUMERIC).to_string();
        let content_disposition = format!(
            "attachment; filename=\"{}\"; filename*=UTF-8''{}",
            archive.filename, encoded_filename
        );

        let presigned_url = state
            .storage
            .generate_presigned_url_raw(
                s3_key,
                300, // 5 minutes
                &content_type,
                &content_disposition,
            )
            .await
            .map_err(|e| {
                tracing::error!("Failed to generate presigned URL for archive: {}", e);
                AppError::Internal("Failed to generate download URL".to_string())
            })?;

        let url = url::Url::parse(&presigned_url)
            .map_err(|_| AppError::Internal("Failed to parse URL".to_string()))?;

        let path = url.path();
        let q = url.query().unwrap_or("");
        let internal_redirect_uri = format!("/minio_protected{}?{}", path, q);

        if single_use {
            state.download_tickets.remove(&ticket);
        }

        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("X-Accel-Redirect", internal_redirect_uri)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_DISPOSITION, content_disposition)
            .header(header::CACHE_CONTROL, "private, no-store")
            .body(Body::empty())
            .unwrap());
    }

    let user_file = UserFiles::find_by_id(ticket_data.file_id.clone())
        .filter(user_files::Column::DeletedAt.is_null())
        .one(&state.db)
        .await?
        .ok_or(AppError::NotFound("File not found or deleted".to_string()))?;

    if user_file.is_folder {
        return Err(AppError::BadRequest("Cannot download a folder".to_string()));
    }

    if user_file.user_id != claims.sub {
        let perm =
            ShareService::get_effective_permission(&state.db, &user_file.id, &claims.sub).await?;
        if perm.as_deref() != Some("download") {
            return Err(AppError::Forbidden(
                "Download permission revoked or view-only".to_string(),
            ));
        }
    }

    ensure_item_unlocked(&state.db, &user_file).await?;

    let storage_file_id = user_file
        .storage_file_id
        .clone()
        .ok_or(AppError::NotFound("Storage file missing".to_string()))?;

    if user_file
        .expires_at
        .is_some_and(|expires| Utc::now() > expires)
    {
        return Err(AppError::Gone("File has expired".to_string()));
    }

    let storage_file = StorageFiles::find_by_id(storage_file_id)
        .one(&state.db)
        .await?
        .ok_or(AppError::NotFound("Storage file not found".to_string()))?;

    if matches!(storage_file.scan_status.as_deref(), Some("infected")) {
        return Err(AppError::Forbidden(format!(
            "File is infected with malware: {}",
            storage_file
                .scan_result
                .as_deref()
                .unwrap_or("unknown threat")
        )));
    }

    // Generate presigned URL and redirect
    let (content_type, content_disposition) =
        resolve_file_headers(&user_file.filename, &storage_file, force_download);

    let presigned_url = state
        .storage
        .generate_presigned_url_raw(
            &storage_file.s3_key,
            300, // 5 minutes
            &content_type,
            &content_disposition,
        )
        .await
        .map_err(|e| {
            tracing::error!("Failed to generate presigned URL: {}", e);
            AppError::Internal("Failed to generate download URL".to_string())
        })?;

    let url = url::Url::parse(&presigned_url).map_err(|e| {
        tracing::error!("Failed to parse presigned URL: {}", e);
        AppError::Internal("Failed to generate download URL".to_string())
    })?;

    // Extract path and query for X-Accel-Redirect
    // Should be /bucket/key?Signature=...
    let path = url.path();
    let query_str = url.query().unwrap_or("");
    let internal_redirect_uri = format!("/minio_protected{}?{}", path, query_str);

    if single_use {
        state.download_tickets.remove(&ticket);
    }

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        // Nginx internal redirect
        .header("X-Accel-Redirect", internal_redirect_uri)
        // Content headers for the client
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_DISPOSITION, content_disposition)
        .header(header::CACHE_CONTROL, "private, no-store");

    if let Some(limit) = ticket_data.bandwidth_limit {
        builder = builder.header("X-Accel-Limit-Rate", limit.to_string());
    }

    Ok(builder.body(Body::empty()).unwrap())
}

/// Resolve content-type and content-disposition for a file.
pub(crate) fn resolve_file_headers(
    filename: &str,
    storage_file: &crate::entities::storage_files::Model,
    force_download: bool,
) -> (String, String) {
    let mut content_type = storage_file
        .mime_type
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());

    if content_type == "application/octet-stream" || content_type == "application/stream" {
        let extension = filename.split('.').next_back().unwrap_or("").to_lowercase();
        content_type = match extension.as_str() {
            "mp4" => "video/mp4".to_string(),
            "webm" => "video/webm".to_string(),
            "ogg" => "video/ogg".to_string(),
            "mp3" => "audio/mpeg".to_string(),
            "wav" => "audio/wav".to_string(),
            "jpg" | "jpeg" => "image/jpeg".to_string(),
            "png" => "image/png".to_string(),
            "gif" => "image/gif".to_string(),
            "webp" => "image/webp".to_string(),
            "svg" => "image/svg+xml".to_string(),
            "pdf" => "application/pdf".to_string(),
            _ => content_type,
        };
    }

    let ascii_filename = filename
        .chars()
        .filter(|c| c.is_ascii() && !c.is_control() && *c != '"' && *c != '\\' && *c != ';')
        .take(64)
        .collect::<String>();
    let fallback_filename = if ascii_filename.is_empty() {
        "file"
    } else {
        &ascii_filename
    };

    let encoded_filename = utf8_percent_encode(filename, NON_ALPHANUMERIC).to_string();

    // Inline rendering only for types a browser cannot execute script in.
    // text/*, image/svg+xml, HTML and anything unknown are forced to download
    // so a same-origin stored-XSS payload can never run under the app's origin.
    let safe_inline = content_type == "application/pdf"
        || content_type.starts_with("video/")
        || content_type.starts_with("audio/")
        || matches!(
            content_type.as_str(),
            "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/bmp" | "image/avif"
        );
    let disposition_type = if !force_download && safe_inline {
        "inline"
    } else {
        "attachment"
    };

    let content_disposition = format!(
        "{}; filename=\"{}\"; filename*=UTF-8''{}",
        disposition_type, fallback_filename, encoded_filename
    );

    (content_type, content_disposition)
}
