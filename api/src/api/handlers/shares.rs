use crate::api::error::AppError;
use crate::api::handlers::captcha::{
    check_rate_limit, clear_cooldown, extract_client_ip, record_secret_failure,
};
use crate::entities::{prelude::*, *};
use crate::services::audit::{AuditEventType, AuditService};
use crate::services::file_service::ensure_item_unlocked;
use crate::services::share_service::ShareService;
use crate::utils::auth::{
    AUTH_COOKIE_NAME, Claims, SHARE_COOKIE_PREFIX, build_http_only_cookie,
    create_share_access_token, extract_bearer_or_cookie, extract_cookie, validate_jwt,
    verify_share_access_token,
};
use axum::{
    Extension, Json,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

// ── Request / Response Types ──────────────────────────────────────────

#[derive(Deserialize, ToSchema)]
pub struct CreateShareRequest {
    pub user_file_id: String,
    pub share_type: String, // "public" or "user"
    pub shared_with_user_id: Option<String>,
    pub shared_with_group_id: Option<String>,
    pub password: Option<String>,
    pub permission: String,    // "view" or "download"
    pub expires_in_hours: i64, // Must be > 0
}

#[derive(Serialize, ToSchema)]
pub struct ShareResponse {
    pub id: String,
    pub user_file_id: String,
    pub share_token: String,
    pub share_type: String,
    pub shared_with_user_id: Option<String>,
    pub shared_with_group_id: Option<String>,
    pub has_password: bool,
    pub permission: String,
    pub expires_at: chrono::DateTime<Utc>,
    pub created_at: chrono::DateTime<Utc>,
    pub shared_by: Option<String>,
    pub filename: Option<String>,
    pub is_folder: Option<bool>,
    pub size: Option<i64>,
    pub mime_type: Option<String>,
    pub parent_id: Option<String>,
    pub is_locked: bool,
}

#[derive(Serialize, ToSchema)]
pub struct ShareAccessLogResponse {
    pub id: String,
    pub accessed_by_user_id: Option<String>,
    pub ip_address: Option<String>,
    pub user_agent: Option<String>,
    pub action: String,
    pub accessed_at: chrono::DateTime<Utc>,
}

#[derive(Serialize, ToSchema)]
pub struct PublicShareInfoResponse {
    pub filename: String,
    pub is_folder: bool,
    pub size: Option<i64>,
    pub mime_type: Option<String>,
    pub permission: String,
    pub requires_password: bool,
    pub expires_at: chrono::DateTime<Utc>,
    pub has_thumbnail: bool,
    pub share_type: String,
    pub requires_auth: bool,
    pub shared_by: Option<String>,
}

#[derive(Deserialize, ToSchema)]
pub struct VerifySharePasswordRequest {
    pub password: String,
}

#[derive(Serialize, ToSchema)]
pub struct VerifySharePasswordResponse {
    pub verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct PublicFileEntry {
    pub id: String,
    pub filename: String,
    pub is_folder: bool,
    pub size: Option<i64>,
    pub mime_type: Option<String>,
    pub created_at: chrono::DateTime<Utc>,
    pub has_thumbnail: bool,
    pub parent_id: Option<String>,
}

#[derive(Deserialize)]
pub struct SharesForFileQuery {
    pub user_file_id: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct UserSearchResult {
    pub id: String,
    pub username: String,
    pub name: Option<String>,
}

#[derive(Deserialize)]
pub struct UserSearchQuery {
    pub q: Option<String>,
}

/// Try to extract JWT claims from request headers, query, or HttpOnly auth cookie (optional auth)
fn try_extract_claims(
    headers: &HeaderMap,
    query_token: Option<&str>,
    jwt_secret: &str,
) -> Option<Claims> {
    let token = extract_bearer_or_cookie(headers, query_token, AUTH_COOKIE_NAME)?;
    validate_jwt(&token, jwt_secret).ok()
}

/// Enforce `/verify` gate for password-protected shares via header, query param, or cookie.
fn require_share_password_verified(
    share: &share_links::Model,
    headers: &HeaderMap,
    query_access_token: Option<&str>,
    jwt_secret: &str,
) -> Result<(), AppError> {
    let Some(ref password_hash) = share.password_hash else {
        return Ok(());
    };

    let cookie_name = format!("{}{}", SHARE_COOKIE_PREFIX, share.id);
    let token = headers
        .get("X-Share-Access-Token")
        .and_then(|h| h.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            query_access_token
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| extract_cookie(headers, &cookie_name));

    match token {
        Some(t) if verify_share_access_token(&t, &share.id, password_hash, jwt_secret) => Ok(()),
        _ => Err(AppError::Forbidden(
            "Password verification required before accessing this share".to_string(),
        )),
    }
}

/// Check if the requesting user is authorized to access a non-public share.
/// Returns Ok(()) if access is allowed, Err if denied.
async fn check_share_access(
    db: &sea_orm::DatabaseConnection,
    share: &share_links::Model,
    user_id: Option<&str>,
) -> Result<(), AppError> {
    match share.share_type.as_str() {
        "public" => Ok(()),
        "user" => {
            let uid = user_id.ok_or_else(|| {
                AppError::Forbidden("Authentication required to access this share".to_string())
            })?;
            // Allow if the user is the creator or the target user
            if uid == share.created_by || share.shared_with_user_id.as_deref() == Some(uid) {
                Ok(())
            } else {
                Err(AppError::Forbidden(
                    "You are not authorized to access this share".to_string(),
                ))
            }
        }
        "group" => {
            let uid = user_id.ok_or_else(|| {
                AppError::Forbidden("Authentication required to access this share".to_string())
            })?;
            // Allow if the user is the creator
            if uid == share.created_by {
                return Ok(());
            }
            // Check group membership
            if let Some(ref group_id) = share.shared_with_group_id {
                let is_member = user_group_members::Entity::find()
                    .filter(user_group_members::Column::UserId.eq(uid))
                    .filter(user_group_members::Column::GroupId.eq(group_id))
                    .one(db)
                    .await?
                    .is_some();
                if is_member {
                    return Ok(());
                }
            }
            Err(AppError::Forbidden(
                "You are not a member of the group this is shared with".to_string(),
            ))
        }
        _ => Ok(()),
    }
}

// ── Authenticated Endpoints ───────────────────────────────────────────

/// Create a share link
#[utoipa::path(
    post,
    path = "/shares",
    request_body = CreateShareRequest,
    responses(
        (status = 201, description = "Share link created", body = ShareResponse),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized")
    ),
    security(("jwt" = []))
)]
pub async fn create_share(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
    Json(req): Json<CreateShareRequest>,
) -> Result<(StatusCode, Json<ShareResponse>), AppError> {
    // Validate
    if req.expires_in_hours <= 0 {
        return Err(AppError::BadRequest("Expiry must be positive".to_string()));
    }
    if req.expires_in_hours > 8760 {
        // max 1 year
        return Err(AppError::BadRequest(
            "Expiry cannot exceed 1 year".to_string(),
        ));
    }
    if !["public", "user", "group"].contains(&req.share_type.as_str()) {
        return Err(AppError::BadRequest(
            "share_type must be 'public', 'user', or 'group'".to_string(),
        ));
    }
    if !["view", "download"].contains(&req.permission.as_str()) {
        return Err(AppError::BadRequest(
            "permission must be 'view' or 'download'".to_string(),
        ));
    }
    if let Some(ref pwd) = req.password
        && pwd.len() > 128
    {
        return Err(AppError::BadRequest(
            "Share password cannot exceed 128 characters".to_string(),
        ));
    }
    if req.share_type == "user" && req.shared_with_user_id.is_none() {
        return Err(AppError::BadRequest(
            "shared_with_user_id required for user share".to_string(),
        ));
    }
    if req.share_type == "group" && req.shared_with_group_id.is_none() {
        return Err(AppError::BadRequest(
            "shared_with_group_id required for group share".to_string(),
        ));
    }

    // F-3: Reject sharing a locked file
    let file_to_share = UserFiles::find_by_id(&req.user_file_id)
        .filter(user_files::Column::UserId.eq(&claims.sub))
        .filter(user_files::Column::DeletedAt.is_null())
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("File not found".to_string()))?;

    ensure_item_unlocked(&state.db, &file_to_share).await?;

    // Group share: prevent non-members from creating shares targeting a group they don't belong to
    if req.share_type == "group" {
        if let Some(ref group_id) = req.shared_with_group_id {
            let is_member = user_group_members::Entity::find()
                .filter(user_group_members::Column::UserId.eq(&claims.sub))
                .filter(user_group_members::Column::GroupId.eq(group_id))
                .one(&state.db)
                .await?
                .is_some();
            if !is_member {
                return Err(AppError::Forbidden(
                    "You are not a member of the target group".to_string(),
                ));
            }
        }
    }

    let expires_at = Utc::now() + chrono::Duration::hours(req.expires_in_hours);

    let share = ShareService::create_share(
        &state.db,
        crate::services::share_service::CreateShareParams {
            user_file_id: req.user_file_id.clone(),
            created_by: claims.sub,
            share_type: req.share_type,
            shared_with_user_id: req.shared_with_user_id,
            shared_with_group_id: req.shared_with_group_id,
            password: req.password,
            permission: req.permission,
            expires_at,
        },
    )
    .await?;

    // Audit log
    let audit = AuditService::new(state.db.clone());
    audit
        .log(
            AuditEventType::ShareCreate,
            Some(share.created_by.clone()),
            Some(share.user_file_id.clone()),
            "create_share",
            "success",
            Some(serde_json::json!({
                "share_id": share.id,
                "share_type": share.share_type,
                "permission": share.permission,
                "has_password": share.password_hash.is_some(),
                "expires_at": share.expires_at.to_rfc3339()
            })),
            None,
        )
        .await;

    // Get the file info for the response
    let user_file = UserFiles::find_by_id(&share.user_file_id)
        .one(&state.db)
        .await?;

    let share_creator = Users::find_by_id(&share.created_by).one(&state.db).await?;
    let creator_name = share_creator.and_then(|u| u.name.clone().or(Some(u.username)));

    Ok((
        StatusCode::CREATED,
        Json(ShareResponse {
            id: share.id,
            user_file_id: share.user_file_id,
            share_token: share.share_token,
            share_type: share.share_type,
            shared_with_user_id: share.shared_with_user_id,
            shared_with_group_id: share.shared_with_group_id,
            has_password: share.password_hash.is_some(),
            permission: share.permission,
            expires_at: share.expires_at,
            created_at: share.created_at.unwrap_or_else(Utc::now),
            shared_by: creator_name,
            filename: user_file.as_ref().map(|f| f.filename.clone()),
            is_folder: user_file.as_ref().map(|f| f.is_folder),
            size: None,
            mime_type: None,
            parent_id: user_file.as_ref().and_then(|f| f.parent_id.clone()),
            is_locked: user_file.as_ref().map(|f| f.is_locked).unwrap_or(false),
        }),
    ))
}

/// List shares (optionally filtered by file)
#[utoipa::path(
    get,
    path = "/shares",
    params(
        ("user_file_id" = Option<String>, Query, description = "Filter by file ID")
    ),
    responses(
        (status = 200, description = "List of shares", body = Vec<ShareResponse>),
        (status = 401, description = "Unauthorized")
    ),
    security(("jwt" = []))
)]
pub async fn list_shares(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
    Query(query): Query<SharesForFileQuery>,
) -> Result<Json<Vec<ShareResponse>>, AppError> {
    let shares: Vec<(share_links::Model, Option<user_files::Model>)> =
        if let Some(ref file_id) = query.user_file_id {
            let items = ShareService::get_shares_for_file(&state.db, file_id, &claims.sub).await?;
            items
                .into_iter()
                .map(|s| (s, None::<user_files::Model>))
                .collect()
        } else {
            ShareService::list_user_shares(&state.db, &claims.sub).await?
        };

    // For filtered-by-file queries, fetch file info once
    let file_info = if let Some(ref file_id) = query.user_file_id {
        UserFiles::find_by_id(file_id).one(&state.db).await?
    } else {
        None
    };

    let share_creator = Users::find_by_id(&claims.sub).one(&state.db).await?;
    let creator_name = share_creator.and_then(|u| u.name.clone().or(Some(u.username.clone())));

    let result: Vec<ShareResponse> = shares
        .into_iter()
        .map(|(share, user_file)| {
            let uf = user_file.as_ref().or(file_info.as_ref());
            ShareResponse {
                id: share.id,
                user_file_id: share.user_file_id,
                share_token: share.share_token,
                share_type: share.share_type,
                shared_with_user_id: share.shared_with_user_id,
                shared_with_group_id: share.shared_with_group_id,
                has_password: share.password_hash.is_some(),
                permission: share.permission,
                expires_at: share.expires_at,
                created_at: share.created_at.unwrap_or_else(Utc::now),
                shared_by: creator_name.clone(),
                filename: uf.map(|f| f.filename.clone()),
                is_folder: uf.map(|f| f.is_folder),
                size: None,
                mime_type: None,
                parent_id: uf.and_then(|f| f.parent_id.clone()),
                is_locked: uf.map(|f| f.is_locked).unwrap_or(false),
            }
        })
        .collect();

    Ok(Json(result))
}

/// List all shares shared WITH the current user (directly or via group)
#[utoipa::path(
    get,
    path = "/shares/incoming",
    responses(
        (status = 200, description = "List of shared items", body = Vec<ShareResponse>),
        (status = 401, description = "Unauthorized")
    ),
    security(("jwt" = []))
)]
pub async fn list_incoming_shares(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<Vec<ShareResponse>>, AppError> {
    let shares = ShareService::list_incoming_shares(&state.db, &claims.sub).await?;

    // ── Least-Privilege Deduplication ──────────────────────────────────
    // When the same file is reachable through multiple shares (e.g. a direct
    // user-share AND a group-share), we must not show it twice with potentially
    // different permissions.
    //
    // Rule:
    //   1. Group all shares by `user_file_id`.
    //   2. "view" is stricter than "download".
    //   3. Within a group, start with the oldest share.  If a stricter share
    //      arrives later, it overrides.  If a NEWER (more recently created)
    //      share comes in AFTER the strictest one has already been applied,
    //      that newer share overrides (the owner explicitly granted more access
    //      after the fact).
    //   => i.e. the win criterion, resolved in creation-time order:
    //        • pick the strictest share seen so far
    //        • but if a share created AFTER the current winner is LESS strict,
    //          it still wins because it represents a later, explicit decision.

    use std::collections::HashMap;

    // permission rank: lower number = stricter
    let permission_rank = |p: &str| if p == "view" { 0u8 } else { 1u8 };

    // Sort ASC by created_at so we process oldest first
    let mut sorted = shares;
    sorted.sort_by_key(|(s, _)| s.created_at.unwrap_or_else(Utc::now));

    // Map: user_file_id -> winning (share, user_file)
    let mut winners: HashMap<String, (share_links::Model, Option<user_files::Model>)> =
        HashMap::new();

    for (share, user_file) in sorted {
        let key = share.user_file_id.clone();
        match winners.get(&key) {
            None => {
                // First share for this file — always wins
                winners.insert(key, (share, user_file));
            }
            Some((current_winner, _)) => {
                let new_created = share.created_at.unwrap_or_else(Utc::now);
                let old_created = current_winner.created_at.unwrap_or_else(Utc::now);
                let new_rank = permission_rank(&share.permission);
                let old_rank = permission_rank(&current_winner.permission);

                let should_replace = if new_created > old_created {
                    // Newer share: it wins unconditionally (explicit later grant)
                    true
                } else {
                    // Same time or older: only replace if strictly more restrictive
                    new_rank < old_rank
                };

                if should_replace {
                    winners.insert(key, (share, user_file));
                }
            }
        }
    }

    // ── Build response from winners ────────────────────────────────────
    let mut result = Vec::new();
    for (_, (share, user_file)) in winners {
        let storage_file = if let Some(ref uf) = user_file {
            if let Some(ref sf_id) = uf.storage_file_id {
                StorageFiles::find_by_id(sf_id).one(&state.db).await?
            } else {
                None
            }
        } else {
            None
        };

        let creator = Users::find_by_id(&share.created_by).one(&state.db).await?;

        result.push(ShareResponse {
            id: share.id,
            user_file_id: share.user_file_id,
            share_token: share.share_token,
            share_type: share.share_type,
            shared_with_user_id: share.shared_with_user_id,
            shared_with_group_id: share.shared_with_group_id,
            has_password: share.password_hash.is_some(),
            permission: share.permission,
            expires_at: share.expires_at,
            created_at: share.created_at.unwrap_or_else(Utc::now),
            shared_by: creator.and_then(|u| u.name.clone().or(Some(u.username.clone()))),
            filename: user_file.as_ref().map(|f| f.filename.clone()),
            is_folder: user_file.as_ref().map(|f| f.is_folder),
            size: storage_file.as_ref().map(|s| s.size),
            mime_type: storage_file.as_ref().and_then(|s| s.mime_type.clone()),
            parent_id: user_file.as_ref().and_then(|f| f.parent_id.clone()),
            is_locked: user_file.as_ref().map(|f| f.is_locked).unwrap_or(false),
        });
    }

    // Sort result by filename for a consistent display order
    result.sort_by(|a, b| {
        let af = a.filename.as_deref().unwrap_or("");
        let bf = b.filename.as_deref().unwrap_or("");
        af.cmp(bf)
    });

    Ok(Json(result))
}

/// Revoke a share link
#[utoipa::path(
    delete,
    path = "/shares/{id}",
    params(("id" = String, Path, description = "Share ID")),
    responses(
        (status = 204, description = "Share revoked"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Share not found")
    ),
    security(("jwt" = []))
)]
pub async fn revoke_share(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
    Path(share_id): Path<String>,
) -> Result<StatusCode, AppError> {
    ShareService::revoke_share(&state.db, &share_id, &claims.sub).await?;

    // Audit log
    let audit = AuditService::new(state.db.clone());
    audit
        .log(
            AuditEventType::ShareRevoke,
            Some(claims.sub),
            Some(share_id),
            "revoke_share",
            "success",
            None,
            None,
        )
        .await;

    Ok(StatusCode::NO_CONTENT)
}

/// Get access logs for a share link
#[utoipa::path(
    get,
    path = "/shares/{id}/logs",
    params(("id" = String, Path, description = "Share ID")),
    responses(
        (status = 200, description = "Access logs", body = Vec<ShareAccessLogResponse>),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Share not found")
    ),
    security(("jwt" = []))
)]
pub async fn get_share_logs(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
    Path(share_id): Path<String>,
) -> Result<Json<Vec<ShareAccessLogResponse>>, AppError> {
    let logs = ShareService::get_access_logs(&state.db, &share_id, &claims.sub).await?;

    let result: Vec<ShareAccessLogResponse> = logs
        .into_iter()
        .map(|log| ShareAccessLogResponse {
            id: log.id,
            accessed_by_user_id: log.accessed_by_user_id,
            ip_address: log.ip_address,
            user_agent: log.user_agent,
            action: log.action,
            accessed_at: log.accessed_at,
        })
        .collect();

    Ok(Json(result))
}

// ── Public Endpoints ──────────────────────────────────────────────────

fn extract_ip(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(',').next().unwrap_or("").trim().to_string())
        .or_else(|| {
            headers
                .get("x-real-ip")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
        })
}

fn extract_user_agent(headers: &HeaderMap) -> Option<String> {
    headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

/// Get shared item info (public)
#[utoipa::path(
    get,
    path = "/share/{token}",
    params(("token" = String, Path, description = "Share token")),
    responses(
        (status = 200, description = "Share info", body = PublicShareInfoResponse),
        (status = 404, description = "Share not found"),
        (status = 410, description = "Share expired")
    )
)]
pub async fn get_public_share(
    State(state): State<crate::AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Result<Json<PublicShareInfoResponse>, AppError> {
    let share = ShareService::get_share_by_token(&state.db, &token).await?;

    let requires_auth = share.share_type != "public";

    // Check access control for non-public shares
    if requires_auth {
        // Here we parse query manually since we didn't inject Query<AuthQuery>
        let claims = try_extract_claims(&headers, None, &state.config.jwt_secret);
        check_share_access(&state.db, &share, claims.as_ref().map(|c| c.sub.as_str())).await?;
    }

    let user_file = UserFiles::find_by_id(&share.user_file_id)
        .filter(user_files::Column::DeletedAt.is_null())
        .one(&state.db)
        .await?
        .ok_or(AppError::NotFound(
            "Shared file no longer exists".to_string(),
        ))?;

    ensure_item_unlocked(&state.db, &user_file).await?;

    if user_file
        .expires_at
        .is_some_and(|expires| Utc::now() > expires)
    {
        return Err(AppError::Gone("Shared file has expired".to_string()));
    }

    let storage_file = if let Some(ref sid) = user_file.storage_file_id {
        StorageFiles::find_by_id(sid).one(&state.db).await?
    } else {
        None
    };

    // Log the view access
    let ip = extract_ip(&headers);
    let ua = extract_user_agent(&headers);
    ShareService::log_access(&state.db, &share.id, None, ip.clone(), ua, "view").await;

    // Audit log
    let audit = AuditService::new(state.db.clone());
    audit
        .log(
            AuditEventType::ShareAccess,
            None,
            Some(share.user_file_id.clone()),
            "share_view",
            "success",
            Some(serde_json::json!({
                "share_id": share.id,
                "filename": user_file.filename,
                "action": "view"
            })),
            ip,
        )
        .await;

    let creator = Users::find_by_id(&share.created_by).one(&state.db).await?;

    Ok(Json(PublicShareInfoResponse {
        filename: user_file.filename,
        is_folder: user_file.is_folder,
        size: storage_file.as_ref().map(|s| s.size),
        mime_type: storage_file.as_ref().and_then(|s| s.mime_type.clone()),
        permission: share.permission.clone(),
        requires_password: share.password_hash.is_some(),
        expires_at: share.expires_at,
        has_thumbnail: storage_file
            .as_ref()
            .map(|s| s.has_thumbnail)
            .unwrap_or(false),
        share_type: share.share_type,
        requires_auth,
        shared_by: creator.and_then(|u| u.name.clone().or(Some(u.username))),
    }))
}

/// Verify share password (public)
#[utoipa::path(
    post,
    path = "/share/{token}/verify",
    params(("token" = String, Path, description = "Share token")),
    request_body = VerifySharePasswordRequest,
    responses(
        (status = 200, description = "Password verification result", body = VerifySharePasswordResponse),
        (status = 404, description = "Share not found"),
        (status = 410, description = "Share expired"),
        (status = 429, description = "Too many failed attempts")
    )
)]
pub async fn verify_share_password(
    State(state): State<crate::AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
    Json(req): Json<VerifySharePasswordRequest>,
) -> Result<Response, AppError> {
    if req.password.len() > 128 {
        return Err(AppError::BadRequest("Password is too long".to_string()));
    }

    let share = ShareService::get_share_by_token(&state.db, &token).await?;

    let ip = extract_ip(&headers);
    let client_ip = extract_client_ip(&headers);
    let rl_key = format!("share_verify:{}:{}", share.id, client_ip);
    check_rate_limit(&state.cooldowns, &rl_key)?;

    let ua = extract_user_agent(&headers);

    let verified = match &share.password_hash {
        Some(hash) => {
            let result = ShareService::verify_password(&req.password, hash)?;
            ShareService::log_access(
                &state.db,
                &share.id,
                None,
                ip.clone(),
                ua,
                if result {
                    "password_verified"
                } else {
                    "password_attempt"
                },
            )
            .await;
            result
        }
        None => true, // No password required
    };

    // Audit log
    let audit = AuditService::new(state.db.clone());
    audit
        .log(
            AuditEventType::ShareAccess,
            None,
            Some(share.user_file_id.clone()),
            if verified {
                "share_password_verified"
            } else {
                "share_password_failed"
            },
            if verified { "success" } else { "failure" },
            Some(serde_json::json!({
                "share_id": share.id,
                "action": "password_verify"
            })),
            ip,
        )
        .await;

    if !verified {
        record_secret_failure(&state.cooldowns, &rl_key);
        return Ok(Json(VerifySharePasswordResponse {
            verified: false,
            access_token: None,
        })
        .into_response());
    }

    clear_cooldown(&state.cooldowns, &rl_key);

    if let Some(ref hash) = share.password_hash {
        let access_token =
            create_share_access_token(&share.id, hash, &state.config.jwt_secret, 3600);
        let mut response = Json(VerifySharePasswordResponse {
            verified: true,
            access_token: Some(access_token.clone()),
        })
        .into_response();

        let cookie_name = format!("{}{}", SHARE_COOKIE_PREFIX, share.id);
        if let Ok(cookie_val) =
            build_http_only_cookie(&cookie_name, &access_token, 3600, Some(&headers)).parse()
        {
            response
                .headers_mut()
                .append(header::SET_COOKIE, cookie_val);
        }
        return Ok(response);
    }

    Ok(Json(VerifySharePasswordResponse {
        verified: true,
        access_token: None,
    })
    .into_response())
}

#[derive(Deserialize)]
pub struct DownloadSharedFileQuery {
    pub file_id: Option<String>,
    pub auth_token: Option<String>,
    pub access_token: Option<String>,
}

/// Download shared file (public)
#[utoipa::path(
    get,
    path = "/share/{token}/download",
    params(
        ("token" = String, Path, description = "Share token"),
        ("file_id" = Option<String>, Query, description = "Child file ID for folder shares")
    ),
    responses(
        (status = 200, description = "File download redirect"),
        (status = 403, description = "Download not permitted"),
        (status = 404, description = "Share not found"),
        (status = 410, description = "Share expired"),
        (status = 423, description = "Item is locked")
    )
)]
pub async fn download_shared_file(
    State(state): State<crate::AppState>,
    Path(token): Path<String>,
    Query(query): Query<DownloadSharedFileQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let share = ShareService::get_share_by_token(&state.db, &token).await?;

    // Check access control for non-public shares
    if share.share_type != "public" {
        let claims = try_extract_claims(
            &headers,
            query.auth_token.as_deref(),
            &state.config.jwt_secret,
        );
        check_share_access(&state.db, &share, claims.as_ref().map(|c| c.sub.as_str())).await?;
    }

    // F-1: Enforce /verify gate for password-protected shares
    require_share_password_verified(
        &share,
        &headers,
        query.access_token.as_deref(),
        &state.config.jwt_secret,
    )?;

    // F-2: View-only shares cannot be downloaded
    if share.permission != "download" {
        return Err(AppError::Forbidden(
            "Download is not permitted for view-only shares".to_string(),
        ));
    }

    // Verify root shared item is neither deleted nor locked nor expired
    let root_file = UserFiles::find_by_id(&share.user_file_id)
        .filter(user_files::Column::DeletedAt.is_null())
        .one(&state.db)
        .await?
        .ok_or(AppError::NotFound(
            "Shared file no longer exists".to_string(),
        ))?;

    ensure_item_unlocked(&state.db, &root_file).await?;

    if root_file
        .expires_at
        .is_some_and(|expires| Utc::now() > expires)
    {
        return Err(AppError::Gone("Shared item has expired".to_string()));
    }

    // If file_id is provided, verify it belongs to the share
    let target_file_id = if let Some(ref fid) = query.file_id {
        if fid == &share.user_file_id {
            fid.clone()
        } else {
            let child = UserFiles::find_by_id(fid)
                .filter(user_files::Column::DeletedAt.is_null())
                .one(&state.db)
                .await?
                .ok_or(AppError::NotFound("File not found".to_string()))?;

            if child.parent_id.as_ref() != Some(&share.user_file_id) {
                return Err(AppError::Forbidden(
                    "File does not belong to this share".to_string(),
                ));
            }
            fid.clone()
        }
    } else {
        share.user_file_id.clone()
    };

    let user_file = if target_file_id == root_file.id {
        root_file
    } else {
        let uf = UserFiles::find_by_id(&target_file_id)
            .filter(user_files::Column::DeletedAt.is_null())
            .one(&state.db)
            .await?
            .ok_or(AppError::NotFound(
                "Shared file no longer exists".to_string(),
            ))?;
        ensure_item_unlocked(&state.db, &uf).await?;
        if uf.expires_at.is_some_and(|expires| Utc::now() > expires) {
            return Err(AppError::Gone("Shared file has expired".to_string()));
        }
        uf
    };

    if user_file.is_folder {
        return Err(AppError::BadRequest("Cannot download a folder".to_string()));
    }

    let storage_file_id = user_file
        .storage_file_id
        .clone()
        .ok_or(AppError::NotFound("Storage file missing".to_string()))?;

    let storage_file = StorageFiles::find_by_id(&storage_file_id)
        .one(&state.db)
        .await?
        .ok_or(AppError::NotFound("Storage file not found".to_string()))?;

    // Security: block infected files
    if matches!(storage_file.scan_status.as_deref(), Some("infected")) {
        return Err(AppError::Forbidden("File is infected".to_string()));
    }

    // Log download
    let ip = extract_ip(&headers);
    let ua = extract_user_agent(&headers);
    ShareService::log_access(&state.db, &share.id, None, ip.clone(), ua, "download").await;

    // Audit log
    let audit = AuditService::new(state.db.clone());
    audit
        .log(
            AuditEventType::ShareAccess,
            None,
            Some(target_file_id.clone()),
            "share_download",
            "success",
            Some(serde_json::json!({
                "share_id": share.id,
                "filename": user_file.filename,
                "action": "download"
            })),
            ip,
        )
        .await;

    // Generate presigned URL
    let content_type = storage_file
        .mime_type
        .clone()
        .or(storage_file.content_type.clone())
        .unwrap_or_else(|| "application/octet-stream".to_string());

    let ascii_filename = user_file
        .filename
        .chars()
        .filter(|c| c.is_ascii() && !c.is_control() && *c != '"' && *c != '\\' && *c != ';')
        .take(64)
        .collect::<String>();
    let fallback_filename = if ascii_filename.is_empty() {
        "file".to_string()
    } else {
        ascii_filename
    };
    let encoded_filename = utf8_percent_encode(&user_file.filename, NON_ALPHANUMERIC).to_string();
    let content_disposition = format!(
        "attachment; filename=\"{}\"; filename*=UTF-8''{}",
        fallback_filename, encoded_filename
    );

    let presigned_url = state
        .storage
        .generate_presigned_url_raw(
            &storage_file.s3_key,
            300,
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

    let path = url.path();
    let url_qs = url.query().unwrap_or("");
    let internal_redirect_uri = format!("/minio_protected{}?{}", path, url_qs);

    // Resolve bandwidth limit for the downloader
    let downloader_id = try_extract_claims(
        &headers,
        query.auth_token.as_deref(),
        &state.config.jwt_secret,
    )
    .map(|c| c.sub)
    .unwrap_or_default();

    let quota = if !downloader_id.is_empty() {
        crate::services::tier_service::TierService::get_user_quota(&state.db, &downloader_id)
            .await?
    } else {
        // Guest/Public limit - use "free" tier settings
        let quota_key = "bandwidth_free".to_string();
        let val = system_settings::Entity::find_by_id(quota_key)
            .one(&state.db)
            .await?
            .map(|s| s.value.parse::<i64>().unwrap_or(5000000))
            .unwrap_or(5000000);
        crate::services::tier_service::QuotaInfo {
            total_size_limit: 0,
            bandwidth_limit_bps: val,
        }
    };

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("X-Accel-Redirect", internal_redirect_uri)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_DISPOSITION, content_disposition)
        .header(header::CACHE_CONTROL, "private, no-store");

    if quota.bandwidth_limit_bps > 0 {
        builder = builder.header("X-Accel-Limit-Rate", quota.bandwidth_limit_bps.to_string());
    }

    Ok(builder.body(Body::empty()).unwrap())
}

/// List shared folder contents (public)
#[utoipa::path(
    get,
    path = "/share/{token}/list",
    params(("token" = String, Path, description = "Share token")),
    responses(
        (status = 200, description = "Folder contents", body = Vec<PublicFileEntry>),
        (status = 404, description = "Share not found"),
        (status = 410, description = "Share expired")
    )
)]
pub async fn list_shared_folder(
    State(state): State<crate::AppState>,
    Path(token): Path<String>,
    Query(query): Query<DownloadSharedFileQuery>,
    headers: HeaderMap,
) -> Result<Json<Vec<PublicFileEntry>>, AppError> {
    let share = ShareService::get_share_by_token(&state.db, &token).await?;

    // Check access control for non-public shares
    if share.share_type != "public" {
        let claims = try_extract_claims(
            &headers,
            query.auth_token.as_deref(),
            &state.config.jwt_secret,
        );
        check_share_access(&state.db, &share, claims.as_ref().map(|c| c.sub.as_str())).await?;
    }

    // F-1: Enforce /verify gate for password-protected shares
    require_share_password_verified(
        &share,
        &headers,
        query.access_token.as_deref(),
        &state.config.jwt_secret,
    )?;

    // Validate that it's a folder and unlocked
    let user_file = UserFiles::find_by_id(&share.user_file_id)
        .filter(user_files::Column::DeletedAt.is_null())
        .one(&state.db)
        .await?
        .ok_or(AppError::NotFound("Shared item not found".to_string()))?;

    ensure_item_unlocked(&state.db, &user_file).await?;

    if user_file
        .expires_at
        .is_some_and(|expires| Utc::now() > expires)
    {
        return Err(AppError::Gone("Shared item has expired".to_string()));
    }

    if !user_file.is_folder {
        return Err(AppError::BadRequest(
            "Only folders can be listed".to_string(),
        ));
    }

    let children = UserFiles::find()
        .filter(user_files::Column::ParentId.eq(&user_file.id))
        .filter(user_files::Column::DeletedAt.is_null())
        .filter(user_files::Column::IsLocked.eq(false))
        .find_also_related(StorageFiles)
        .all(&state.db)
        .await?;

    let now = Utc::now();
    let result = children
        .into_iter()
        .filter(|(child, _)| child.expires_at.is_none_or(|exp| now <= exp))
        .map(|(child, storage)| PublicFileEntry {
            id: child.id,
            filename: child.filename,
            is_folder: child.is_folder,
            size: storage.as_ref().map(|s| s.size),
            mime_type: storage.as_ref().and_then(|s| s.mime_type.clone()),
            created_at: child.created_at.unwrap_or_else(Utc::now),
            has_thumbnail: storage.as_ref().map(|s| s.has_thumbnail).unwrap_or(false),
            parent_id: child.parent_id,
        })
        .collect();

    // Log access
    let ip = extract_ip(&headers);
    let ua = extract_user_agent(&headers);
    ShareService::log_access(&state.db, &share.id, None, ip.clone(), ua, "list").await;

    // Audit log
    let audit = AuditService::new(state.db.clone());
    audit
        .log(
            AuditEventType::ShareAccess,
            None,
            Some(share.user_file_id),
            "share_list_folder",
            "success",
            Some(serde_json::json!({
                "share_id": share.id,
                "folder_name": user_file.filename,
                "action": "list"
            })),
            ip,
        )
        .await;

    Ok(Json(result))
}

/// Get shared thumbnail (public)
#[utoipa::path(
    get,
    path = "/share/{token}/thumbnail",
    params(
        ("token" = String, Path, description = "Share token"),
        ("file_id" = Option<String>, Query, description = "Filter by child file ID")
    ),
    responses(
        (status = 200, description = "Thumbnail image stream"),
        (status = 404, description = "Thumbnail not found or access denied")
    )
)]
pub async fn get_public_share_thumbnail(
    State(state): State<crate::AppState>,
    Path(token): Path<String>,
    Query(query): Query<DownloadSharedFileQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let share = ShareService::get_share_by_token(&state.db, &token).await?;

    // Check access control for non-public shares
    if share.share_type != "public" {
        let claims = try_extract_claims(
            &headers,
            query.auth_token.as_deref(),
            &state.config.jwt_secret,
        );
        check_share_access(&state.db, &share, claims.as_ref().map(|c| c.sub.as_str())).await?;
    }

    // F-1: Enforce /verify gate for password-protected shares
    require_share_password_verified(
        &share,
        &headers,
        query.access_token.as_deref(),
        &state.config.jwt_secret,
    )?;

    let root_file = UserFiles::find_by_id(&share.user_file_id)
        .filter(user_files::Column::DeletedAt.is_null())
        .one(&state.db)
        .await?
        .ok_or(AppError::NotFound("File not found".to_string()))?;

    ensure_item_unlocked(&state.db, &root_file).await?;

    if root_file
        .expires_at
        .is_some_and(|expires| Utc::now() > expires)
    {
        return Err(AppError::Gone("Shared item has expired".to_string()));
    }

    let target_file_id = if let Some(ref fid) = query.file_id {
        if fid == &share.user_file_id {
            fid.clone()
        } else {
            let child = UserFiles::find_by_id(fid)
                .filter(user_files::Column::DeletedAt.is_null())
                .one(&state.db)
                .await?
                .ok_or(AppError::NotFound("File not found".to_string()))?;

            if child.parent_id.as_ref() != Some(&share.user_file_id) {
                return Err(AppError::Forbidden("Unauthorized access".to_string()));
            }
            fid.clone()
        }
    } else {
        share.user_file_id.clone()
    };

    let user_file = if target_file_id == root_file.id {
        root_file
    } else {
        let uf = UserFiles::find_by_id(&target_file_id)
            .filter(user_files::Column::DeletedAt.is_null())
            .one(&state.db)
            .await?
            .ok_or(AppError::NotFound("File not found".to_string()))?;
        ensure_item_unlocked(&state.db, &uf).await?;
        if uf.expires_at.is_some_and(|expires| Utc::now() > expires) {
            return Err(AppError::Gone("Shared file has expired".to_string()));
        }
        uf
    };

    let storage_file_id = user_file
        .storage_file_id
        .ok_or(AppError::NotFound("Storage missing".to_string()))?;

    let storage_file = StorageFiles::find_by_id(storage_file_id.clone())
        .one(&state.db)
        .await?
        .ok_or(AppError::NotFound("File entry missing".to_string()))?;

    if !storage_file.has_thumbnail {
        return Err(AppError::NotFound("No thumbnail".to_string()));
    }

    let thumbnail_key = format!("thumbnails/{}.webp", storage_file_id);
    let presigned_url = state
        .storage
        .generate_presigned_url_raw(&thumbnail_key, 300, "image/webp", "inline")
        .await
        .map_err(|_| AppError::Internal("Presigner error".to_string()))?;

    let url =
        url::Url::parse(&presigned_url).map_err(|_| AppError::Internal("Bad URL".to_string()))?;
    let path = url.path();
    let q = url.query().unwrap_or("");
    let internal_redirect_uri = format!("/minio_protected{}?{}", path, q);

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("X-Accel-Redirect", internal_redirect_uri)
        .header("Content-Type", "image/webp")
        .header("Cache-Control", "private, no-store")
        .body(Body::empty())
        .unwrap())
}

// ── User Search for Sharing ───────────────────────────────────────────

/// Search users for sharing purposes (any authenticated user)
pub async fn search_users_for_sharing(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
    Query(query): Query<UserSearchQuery>,
) -> Result<Json<Vec<UserSearchResult>>, AppError> {
    let q = query.q.unwrap_or_default().trim().to_string();
    if q.len() > 100 {
        return Err(AppError::BadRequest("Search query too long".to_string()));
    }
    if q.len() < 2 {
        return Ok(Json(vec![]));
    }

    let users_list = Users::find()
        .filter(users::Column::IsAdmin.eq(false))
        .filter(users::Column::Id.ne(&claims.sub))
        .filter(
            sea_orm::Condition::any()
                .add(users::Column::Username.contains(&q))
                .add(users::Column::Name.contains(&q)),
        )
        .limit(10)
        .all(&state.db)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let result = users_list
        .into_iter()
        .map(|u| UserSearchResult {
            id: u.id,
            username: u.username,
            name: u.name,
        })
        .collect();

    Ok(Json(result))
}
