use crate::api::error::AppError;
use crate::entities::{prelude::*, user_file_facts, users};
use crate::utils::auth::{
    AUTH_COOKIE_NAME, Claims, build_signed_avatar_url, extract_bearer_or_cookie, validate_jwt,
    verify_avatar_signature,
};
use argon2::{
    Argon2,
    password_hash::{PasswordHasher, PasswordVerifier, SaltString, rand_core::OsRng},
};
use axum::{
    Extension, Json,
    extract::{Multipart, Path, Query, State},
    http::{HeaderMap, header},
    response::IntoResponse,
};
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;
use validator::Validate;

use chrono::Utc;

const MAX_AVATAR_BYTES: usize = 5 * 1024 * 1024;

fn format_user_avatar_url(
    user_id: &str,
    stored_url: Option<String>,
    jwt_secret: &str,
) -> Option<String> {
    stored_url.map(|url| {
        if url.starts_with("/users/") {
            let tag = url
                .split('?')
                .nth(1)
                .and_then(|qs| qs.split('&').find_map(|pair| pair.strip_prefix("t=")));
            build_signed_avatar_url(user_id, tag, jwt_secret)
        } else {
            url
        }
    })
}

fn is_valid_image_magic(data: &[u8]) -> bool {
    // JPEG: FF D8 FF
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return true;
    }
    // PNG: 89 50 4E 47 0D 0A 1A 0A
    if data.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return true;
    }
    // GIF: GIF87a or GIF89a
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return true;
    }
    // WebP: RIFF....WEBP
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return true;
    }
    false
}

#[derive(Serialize, ToSchema, Deserialize)]
pub struct UserProfileResponse {
    pub id: String,
    pub username: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub avatar_url: Option<String>,
    pub is_admin: bool,
}

#[derive(Deserialize, ToSchema, Validate)]
pub struct UpdateProfileRequest {
    #[validate(
        email(message = "Invalid email format"),
        length(max = 254, message = "Email cannot exceed 254 characters")
    )]
    pub email: Option<String>,
    #[validate(length(min = 1, max = 100))]
    pub name: Option<String>,
    #[validate(length(
        min = 8,
        max = 128,
        message = "Password must be between 8 and 128 characters"
    ))]
    pub password: Option<String>,
    /// Required whenever `password` is set: proof the caller holds the current secret.
    pub current_password: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct AvatarResponse {
    pub url: String,
}

#[utoipa::path(
    get,
    path = "/users/me",
    responses(
        (status = 200, description = "Profile retrieved successfully", body = UserProfileResponse),
        (status = 401, description = "Unauthorized")
    ),
    security(
        ("jwt" = [])
    )
)]
pub async fn get_profile(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<UserProfileResponse>, AppError> {
    let user = Users::find_by_id(&claims.sub)
        .one(&state.db)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("User not found".to_string()))?;

    let avatar_url = format_user_avatar_url(&user.id, user.avatar_url, &state.config.jwt_secret);

    Ok(Json(UserProfileResponse {
        id: user.id,
        username: user.username,
        email: user.email,
        name: user.name,
        avatar_url,
        is_admin: user.is_admin,
    }))
}

#[utoipa::path(
    put,
    path = "/users/me",
    request_body = UpdateProfileRequest,
    responses(
        (status = 200, description = "Profile updated successfully", body = UserProfileResponse),
        (status = 401, description = "Unauthorized")
    ),
    security(
        ("jwt" = [])
    )
)]
pub async fn update_profile(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
    Json(payload): Json<UpdateProfileRequest>,
) -> Result<Json<UserProfileResponse>, AppError> {
    payload.validate().map_err(|e| {
        tracing::error!("Validation failed for update_profile: {}", e);
        AppError::BadRequest(e.to_string())
    })?;

    let user = Users::find_by_id(&claims.sub)
        .one(&state.db)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("User not found".to_string()))?;

    let current_hash = user.password_hash.clone();
    let mut active: users::ActiveModel = user.into();

    if let Some(email) = payload.email {
        active.email = Set(Some(email));
    }
    if let Some(name) = payload.name {
        active.name = Set(Some(name));
    }
    if let Some(password) = payload.password
        && !password.is_empty()
    {
        // Re-authenticate before rotating the credential. Accounts without a
        // password (e.g. OIDC-only) have nothing to verify, so may set one.
        let argon2 = Argon2::default();
        if let Some(ref current_hash) = current_hash {
            let current = payload.current_password.clone().ok_or_else(|| {
                AppError::BadRequest("current_password is required to change password".to_string())
            })?;
            argon2
                .verify_password(
                    current.as_bytes(),
                    &argon2::PasswordHash::new(current_hash).map_err(|_| {
                        AppError::Internal("Stored password hash is invalid".to_string())
                    })?,
                )
                .map_err(|_| AppError::BadRequest("current_password is incorrect".to_string()))?;
        }
        let salt = SaltString::generate(&mut OsRng);
        let password_hash = argon2
            .hash_password(password.as_bytes(), &salt)
            .map_err(|e| AppError::Internal(e.to_string()))?
            .to_string();
        active.password_hash = Set(Some(password_hash));
    }

    let updated = active
        .update(&state.db)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let avatar_url =
        format_user_avatar_url(&updated.id, updated.avatar_url, &state.config.jwt_secret);

    Ok(Json(UserProfileResponse {
        id: updated.id,
        username: updated.username,
        email: updated.email,
        name: updated.name,
        avatar_url,
        is_admin: updated.is_admin,
    }))
}

#[utoipa::path(
    post,
    path = "/users/me/avatar",
    request_body(content = Object, description = "Avatar image file", content_type = "multipart/form-data"),
    responses(
        (status = 200, description = "Avatar uploaded successfully", body = AvatarResponse),
        (status = 400, description = "Invalid image file"),
        (status = 401, description = "Unauthorized")
    ),
    security(
        ("jwt" = [])
    )
)]
pub async fn upload_avatar(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
    mut multipart: Multipart,
) -> Result<Json<AvatarResponse>, AppError> {
    let field = multipart
        .next_field()
        .await
        .map_err(|e| AppError::BadRequest(e.to_string()))?
        .ok_or_else(|| AppError::BadRequest("No file found in request".to_string()))?;

    let _field_name = field.name().unwrap_or("file").to_string();
    let data = field
        .bytes()
        .await
        .map_err(|e| AppError::BadRequest(e.to_string()))?
        .to_vec();

    if data.is_empty() || data.len() > MAX_AVATAR_BYTES {
        return Err(AppError::BadRequest(format!(
            "Avatar size must be between 1 byte and {} MB",
            MAX_AVATAR_BYTES / (1024 * 1024)
        )));
    }

    if !is_valid_image_magic(&data) {
        return Err(AppError::BadRequest(
            "Invalid image format (only JPEG, PNG, GIF, or WebP are allowed)".to_string(),
        ));
    }

    // Store in MinIO under avatars/ folder
    let storage_key = format!("avatars/{}.jpg", claims.sub);

    state
        .storage
        .upload_file(&storage_key, data)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to upload avatar: {}", e)))?;

    // Update user avatar_url (store base cache-busted path, return signed URL)
    let user = Users::find_by_id(&claims.sub)
        .one(&state.db)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("User not found".to_string()))?;

    let mut active: users::ActiveModel = user.into();
    let cache_tag = Uuid::new_v4().to_string();
    let stored_url = format!("/users/avatar/{}?t={}", claims.sub, cache_tag);
    active.avatar_url = Set(Some(stored_url));
    active
        .update(&state.db)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let signed_url =
        build_signed_avatar_url(&claims.sub, Some(&cache_tag), &state.config.jwt_secret);

    Ok(Json(AvatarResponse { url: signed_url }))
}

#[utoipa::path(
    get,
    path = "/users/avatar/{user_id}",
    responses(
        (status = 200, description = "Avatar image"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Avatar not found")
    )
)]
pub async fn get_avatar(
    Path(user_id): Path<String>,
    State(state): State<crate::AppState>,
    headers: HeaderMap,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Result<impl IntoResponse, AppError> {
    if Uuid::parse_str(&user_id).is_err() {
        return Err(AppError::BadRequest("Invalid user ID".to_string()));
    }

    let sig_valid = params
        .get("exp")
        .and_then(|e| e.parse::<i64>().ok())
        .zip(params.get("sig"))
        .is_some_and(|(exp, sig)| {
            verify_avatar_signature(&user_id, exp, sig, &state.config.jwt_secret)
        });

    if !sig_valid {
        let token = extract_bearer_or_cookie(
            &headers,
            params.get("token").map(|s| s.as_str()),
            AUTH_COOKIE_NAME,
        )
        .ok_or_else(|| {
            AppError::Unauthorized("Authentication or signed avatar URL required".to_string())
        })?;

        let claims = validate_jwt(&token, &state.config.jwt_secret)
            .map_err(|_| AppError::Unauthorized("Invalid authentication token".to_string()))?;

        if claims.sub != user_id {
            let caller = Users::find_by_id(&claims.sub)
                .one(&state.db)
                .await
                .map_err(|e| AppError::Internal(e.to_string()))?;
            if !caller.is_some_and(|u| u.is_admin) {
                return Err(AppError::Forbidden(
                    "Not authorized to view this user's avatar".to_string(),
                ));
            }
        }
    }

    // Try common extensions, prioritizing jpg since that's what we upload
    for ext in &["jpg", "png", "jpeg", "gif", "webp"] {
        let key = format!("avatars/{}.{}", user_id, ext);
        if let Ok(data) = state.storage.get_file(&key).await {
            let mime = match *ext {
                "png" => "image/png",
                "jpg" | "jpeg" => "image/jpeg",
                "gif" => "image/gif",
                "webp" => "image/webp",
                _ => "application/octet-stream",
            };
            return Ok((
                [
                    (header::CONTENT_TYPE, mime),
                    (header::CACHE_CONTROL, "private, no-store"),
                ],
                data,
            )
                .into_response());
        }
    }

    Err(AppError::NotFound("Avatar not found".to_string()))
}

#[derive(Serialize, ToSchema)]
pub struct UserFactsResponse {
    #[serde(flatten)]
    pub facts: user_file_facts::Model,
    pub storage_limit: i64,
    pub bandwidth_limit: i64,
}

#[utoipa::path(
    get,
    path = "/users/me/facts",
    responses(
        (status = 200, description = "Facts retrieved successfully", body = UserFactsResponse),
        (status = 401, description = "Unauthorized")
    ),
    security(
        ("jwt" = [])
    )
)]
pub async fn get_user_facts(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<UserFactsResponse>, AppError> {
    let facts = UserFileFacts::find_by_id(&claims.sub)
        .one(&state.db)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let should_update = match &facts {
        None => true,
        Some(f) => {
            let age = Utc::now() - f.updated_at;
            age > chrono::Duration::seconds(10)
        }
    };

    let resolved_facts = if should_update {
        crate::services::facts_service::FactsService::update_user_facts(&state.db, &claims.sub)
            .await?;
        UserFileFacts::find_by_id(&claims.sub)
            .one(&state.db)
            .await
            .map_err(|e| AppError::Internal(e.to_string()))?
            .ok_or_else(|| AppError::Internal("Failed to generate facts".to_string()))?
    } else {
        facts.unwrap()
    };

    let quota =
        crate::services::tier_service::TierService::get_user_quota(&state.db, &claims.sub).await?;

    Ok(Json(UserFactsResponse {
        facts: resolved_facts,
        storage_limit: quota.total_size_limit,
        bandwidth_limit: quota.bandwidth_limit_bps,
    }))
}

pub async fn list_my_groups(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<Vec<crate::api::handlers::admin_groups::GroupResponse>>, AppError> {
    use crate::entities::{user_group_members, user_groups};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    // Check if user is admin
    let user = Users::find_by_id(&claims.sub)
        .one(&state.db)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("User not found".to_string()))?;

    let groups = if user.is_admin {
        // Admins can see and share to any group
        user_groups::Entity::find()
            .all(&state.db)
            .await
            .map_err(|e| AppError::Internal(e.to_string()))?
    } else {
        // Regular users only see groups they are members of
        let members = user_group_members::Entity::find()
            .filter(user_group_members::Column::UserId.eq(&claims.sub))
            .find_also_related(user_groups::Entity)
            .all(&state.db)
            .await
            .map_err(|e| AppError::Internal(e.to_string()))?;

        members.into_iter().filter_map(|(_m, g)| g).collect()
    };

    let res = groups
        .into_iter()
        .map(|group| crate::api::handlers::admin_groups::GroupResponse {
            id: group.id,
            name: group.name,
            description: group.description,
        })
        .collect();

    Ok(Json(res))
}
