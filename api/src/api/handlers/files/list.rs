use crate::api::error::AppError;
use crate::entities::{prelude::*, *};
use crate::services::file_service::{ensure_item_unlocked, has_locked_ancestor};
use crate::utils::auth::Claims;
use axum::{
    Extension, Json,
    extract::{Query, State},
};
use chrono::Utc;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
    RelationTrait,
    sea_query::{Expr, Func},
};

use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;
use validator::Validate;

use super::types::*;

#[derive(Serialize, ToSchema)]
pub struct FolderStatsResponse {
    pub total_items: u64,
    pub total_size: u64,
    pub file_count: u64,
    pub folder_count: u64,
}

#[utoipa::path(
    get,
    path = "/files",
    params(
        ("parent_id" = Option<String>, Query, description = "Parent Folder ID"),
        ("search" = Option<String>, Query, description = "Search query")
    ),
    responses(
        (status = 200, description = "List of user files", body = Vec<FileMetadata>),
        (status = 401, description = "Unauthorized")
    ),
    security(
        ("jwt" = [])
    )
)]
pub async fn list_files(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
    Query(query): Query<ListFilesQuery>,
) -> Result<Json<Vec<FileMetadataResponse>>, AppError> {
    query
        .validate()
        .map_err(|e| AppError::BadRequest(e.to_string()))?;

    if let (Some(min), Some(max)) = (query.min_size, query.max_size)
        && min > max
    {
        return Err(AppError::BadRequest(
            "min_size cannot be greater than max_size".to_string(),
        ));
    }

    let mut cond = Condition::all()
        .add(user_files::Column::UserId.eq(&claims.sub))
        .add(user_files::Column::DeletedAt.is_null()); // Exclude soft-deleted items

    // Basic filters
    if let Some(ref parent) = query.parent_id {
        if parent == "root" {
            cond = cond.add(user_files::Column::ParentId.is_null());
        } else {
            // F-11: Enforce ancestor lock check on the requested parent folder
            if let Some(parent_folder) = UserFiles::find_by_id(parent)
                .filter(user_files::Column::UserId.eq(&claims.sub))
                .filter(user_files::Column::DeletedAt.is_null())
                .one(&state.db)
                .await?
            {
                ensure_item_unlocked(&state.db, &parent_folder).await?;
            }
            cond = cond.add(user_files::Column::ParentId.eq(parent));
        }
    } else if query.search.is_none()
        && query.tags.is_none()
        && query.category.is_none()
        && query.is_favorite.is_none()
    {
        cond = cond.add(user_files::Column::ParentId.is_null());
    }

    if let Some(fav) = query.is_favorite {
        cond = cond.add(user_files::Column::IsFavorite.eq(fav));
    }

    let mut sqlite_regex: Option<regex::Regex> = None;
    if let Some(ref search) = query.search {
        if query.regex.unwrap_or(false) {
            let compiled = regex::RegexBuilder::new(search)
                .size_limit(64 * 1024)
                .case_insensitive(true)
                .build()
                .map_err(|_| {
                    AppError::BadRequest("Invalid regular expression pattern".to_string())
                })?;

            if state.db.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
                cond = cond.add(
                    Expr::col(user_files::Column::Filename)
                        .binary(sea_orm::sea_query::BinOper::Custom("~*"), Expr::val(search)),
                );
            } else {
                sqlite_regex = Some(compiled);
            }
        } else if query.wildcard.unwrap_or(false) {
            // Use LIKE with the search string as is (user provides % or *)
            let pattern = search.replace('*', "%").replace('?', "_");
            cond = cond.add(user_files::Column::Filename.like(pattern));
        } else {
            // Case-insensitive search using ILIKE (Postgres) or LOWER LIKE (SQLite)
            if state.db.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
                cond = cond.add(Expr::col(user_files::Column::Filename).binary(
                    sea_orm::sea_query::BinOper::Custom("ILIKE"),
                    Expr::val(format!("%{}%", search)),
                ));
            } else {
                cond = cond.add(
                    Expr::expr(Func::lower(Expr::col(user_files::Column::Filename)))
                        .like(format!("%{}%", search.to_lowercase())),
                );
            }
        }
    }

    if let Some(start) = query.start_date {
        cond = cond.add(user_files::Column::CreatedAt.gte(start));
    }
    if let Some(end) = query.end_date {
        cond = cond.add(user_files::Column::CreatedAt.lte(end));
    }

    // Use SelectTwo to fetch both UserFiles and StorageFiles (JOIN storage_files)
    let mut select = UserFiles::find()
        .find_also_related(StorageFiles)
        .filter(cond);

    // Filter by StorageFiles info
    if let Some(min) = query.min_size {
        select = select.filter(storage_files::Column::Size.gte(min));
    }
    if let Some(max) = query.max_size {
        select = select.filter(storage_files::Column::Size.lte(max));
    }

    // Join with FileMetadata for category filter
    if let Some(cat) = query.category {
        // We join FileMetadata using the already joined StorageFiles
        select = select
            .join(
                sea_orm::JoinType::InnerJoin,
                storage_files::Relation::FileMetadata.def(),
            )
            .filter(file_metadata::Column::Category.eq(cat));
    }

    // Tags filter (Intersection logic)
    if let Some(tags_str) = query.tags {
        let tag_list: Vec<String> = tags_str.split(',').map(|s| s.trim().to_string()).collect();
        if let Some(tag_name) = tag_list.first() {
            select = select
                .join(
                    sea_orm::JoinType::InnerJoin,
                    user_files::Relation::FileTags.def(),
                )
                .join(
                    sea_orm::JoinType::InnerJoin,
                    file_tags::Relation::Tags.def(),
                )
                .filter(tags::Column::Name.eq(tag_name));
        }
    }

    if query.similarity.unwrap_or(false) {
        if let Some(q) = query.search.as_ref() {
            if state.db.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
                select = select.order_by_desc(Expr::cust_with_values(
                    "similarity(filename, $1)",
                    [sea_orm::Value::from(q)],
                ));
            }
            if sqlite_regex.is_none() {
                select = select.limit(query.limit.unwrap_or(15));
                if let Some(offset) = query.offset {
                    select = select.offset(offset);
                }
            }
        } else {
            select = select.order_by_desc(user_files::Column::CreatedAt);
        }
    } else {
        select = select.order_by_desc(user_files::Column::CreatedAt);
        if sqlite_regex.is_none() {
            if let Some(limit) = query.limit {
                select = select.limit(limit);
            }
            if let Some(offset) = query.offset {
                select = select.offset(offset);
            }
        }
    }

    let mut items = select.all(&state.db).await.map_err(|e| {
        if query.regex.unwrap_or(false) {
            let msg = e.to_string().to_lowercase();
            if msg.contains("regular expression") || msg.contains("regexp") {
                return AppError::BadRequest("Invalid regular expression pattern".to_string());
            }
        }
        AppError::Database(e)
    })?;

    if let Some(ref re) = sqlite_regex {
        items.retain(|(uf, _)| re.is_match(&uf.filename));
        if let Some(offset) = query.offset {
            items = items.into_iter().skip(offset as usize).collect();
        }
        if let Some(limit) = query.limit {
            items.truncate(limit as usize);
        } else if query.similarity.unwrap_or(false) {
            items.truncate(15);
        }
    }

    let mut result = Vec::new();
    for (user_file, storage_file) in items {
        // F-11: When listing across folders (search/tags/favorites), hide items inside locked folders
        if query.parent_id.is_none()
            && user_file.parent_id.is_some()
            && has_locked_ancestor(&state.db, &user_file).await?
        {
            continue;
        }

        // Fetch tags and metadata for response
        let tags_items = Tags::find()
            .join(sea_orm::JoinType::InnerJoin, tags::Relation::FileTags.def())
            .filter(file_tags::Column::UserFileId.eq(&user_file.id))
            .all(&state.db)
            .await
            .unwrap_or_default();

        let tags_vec: Vec<String> = tags_items.into_iter().map(|t| t.name).collect();

        let metadata = if let Some(ref sf) = storage_file {
            FileMetadata::find()
                .filter(file_metadata::Column::StorageFileId.eq(&sf.id))
                .one(&state.db)
                .await
                .ok()
                .flatten()
        } else {
            None
        };

        let share_token = crate::services::share_service::ShareService::get_active_share_token(
            &state.db,
            &user_file.id,
        )
        .await
        .unwrap_or(None);

        let is_shared = share_token.is_some();

        result.push(FileMetadataResponse {
            id: user_file.id,
            filename: user_file.filename,
            size: storage_file.as_ref().map(|s| s.size),
            mime_type: storage_file.as_ref().and_then(|s| s.mime_type.clone()),
            is_folder: user_file.is_folder,
            parent_id: user_file.parent_id,
            created_at: user_file.created_at.unwrap_or_else(Utc::now),
            updated_at: user_file.updated_at.unwrap_or_else(Utc::now),
            expires_at: user_file.expires_at,
            tags: tags_vec,
            category: metadata.as_ref().map(|m| m.category.clone()),
            extra_metadata: metadata.map(|m| m.metadata),
            scan_status: storage_file.as_ref().and_then(|s| s.scan_status.clone()),
            scan_result: storage_file.as_ref().and_then(|s| s.scan_result.clone()),
            hash: storage_file.as_ref().map(|s| s.hash.clone()),
            is_favorite: user_file.is_favorite,
            has_thumbnail: storage_file
                .as_ref()
                .map(|s| s.has_thumbnail)
                .unwrap_or(false),
            is_encrypted: storage_file
                .as_ref()
                .map(|s| s.is_encrypted)
                .unwrap_or(false),
            is_shared,
            share_token,
            is_system: user_file.is_system,
            is_locked: user_file.is_locked,
        });
    }

    Ok(Json(result))
}

#[utoipa::path(
    get,
    path = "/files/{id}/path",
    params(
        ("id" = String, Path, description = "Folder ID")
    ),
    responses(
        (status = 200, description = "Folder path breadcrumbs", body = Vec<FileMetadataResponse>),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Folder not found")
    ),
    security(
        ("jwt" = [])
    )
)]
pub async fn get_folder_path(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<Vec<FileMetadataResponse>>, AppError> {
    let mut path = Vec::new();
    let mut current_id = Some(id);

    while let Some(id_str) = current_id {
        if id_str == "0" || id_str == "root" {
            break;
        }

        let folder = UserFiles::find_by_id(id_str)
            .filter(user_files::Column::UserId.eq(&claims.sub))
            .filter(user_files::Column::DeletedAt.is_null())
            .one(&state.db)
            .await?
            .ok_or(AppError::NotFound("Folder not found".to_string()))?;

        if !folder.is_folder {
            return Err(AppError::BadRequest("ID is not a folder".to_string()));
        }

        path.insert(
            0,
            FileMetadataResponse {
                id: folder.id.clone(),
                filename: folder.filename.clone(),
                size: None,
                mime_type: None,
                is_folder: true,
                parent_id: folder.parent_id.clone(),
                created_at: folder.created_at.unwrap_or_else(Utc::now),
                updated_at: folder.updated_at.unwrap_or_else(Utc::now),
                expires_at: folder.expires_at,
                tags: Vec::new(),
                category: None,
                extra_metadata: None,
                scan_status: None,
                scan_result: None,
                hash: None,
                is_favorite: folder.is_favorite,
                has_thumbnail: false,
                is_encrypted: false,
                is_shared: false,
                share_token: None,
                is_system: folder.is_system,
                is_locked: folder.is_locked,
            },
        );

        current_id = folder.parent_id;
    }

    Ok(Json(path))
}

#[utoipa::path(
    get,
    path = "/folders/tree",
    responses(
        (status = 200, description = "All folders for navigation tree", body = Vec<FolderTreeEntry>),
        (status = 401, description = "Unauthorized")
    ),
    security(
        ("jwt" = [])
    )
)]
pub async fn folder_tree(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<Vec<FolderTreeEntry>>, AppError> {
    let folders = UserFiles::find()
        .filter(
            Condition::all()
                .add(user_files::Column::UserId.eq(&claims.sub))
                .add(user_files::Column::IsFolder.eq(true))
                .add(user_files::Column::DeletedAt.is_null()),
        )
        .order_by_asc(user_files::Column::Filename)
        .all(&state.db)
        .await?;

    let mut result = Vec::with_capacity(folders.len());
    for f in folders {
        if f.parent_id.is_some() && has_locked_ancestor(&state.db, &f).await? {
            continue;
        }
        result.push(FolderTreeEntry {
            id: f.id,
            filename: f.filename,
            parent_id: f.parent_id,
            is_system: f.is_system,
        });
    }

    Ok(Json(result))
}

#[utoipa::path(
    get,
    path = "/files/{id}/stats",
    params(
        ("id" = String, Path, description = "Folder ID")
    ),
    responses(
        (status = 200, description = "Folder statistics", body = FolderStatsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Folder not found")
    ),
    security(
        ("jwt" = [])
    )
)]
pub async fn get_folder_stats(
    State(state): State<crate::AppState>,
    Extension(claims): Extension<Claims>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<FolderStatsResponse>, AppError> {
    Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("Invalid folder ID".to_string()))?;

    // 1. First ensure the folder exists, belongs to the user, and is unlocked
    let folder = UserFiles::find_by_id(id.clone())
        .filter(user_files::Column::UserId.eq(&claims.sub))
        .filter(user_files::Column::DeletedAt.is_null())
        .one(&state.db)
        .await?
        .ok_or(AppError::NotFound("Folder not found".to_string()))?;

    ensure_item_unlocked(&state.db, &folder).await?;

    // 2. Fetch all descendants recursively using bound parameters
    let db_backend = state.db.get_database_backend();
    let stmt = if db_backend == sea_orm::DatabaseBackend::Postgres {
        sea_orm::Statement::from_sql_and_values(
            db_backend,
            r#"
            WITH RECURSIVE descendants AS (
                SELECT id, is_folder, storage_file_id
                FROM user_files
                WHERE parent_id = $1 AND user_id = $2 AND deleted_at IS NULL
                UNION ALL
                SELECT u.id, u.is_folder, u.storage_file_id
                FROM user_files u
                INNER JOIN descendants d ON u.parent_id = d.id
                WHERE u.user_id = $2 AND u.deleted_at IS NULL
            )
            SELECT
                COUNT(*) as total_items,
                COALESCE(SUM(s.size), 0)::bigint as total_size,
                COUNT(*) FILTER (WHERE descendants.is_folder = false) as file_count,
                COUNT(*) FILTER (WHERE descendants.is_folder = true) as folder_count
            FROM descendants
            LEFT JOIN storage_files s ON descendants.storage_file_id = s.id
            "#,
            [id.into(), claims.sub.clone().into()],
        )
    } else {
        sea_orm::Statement::from_sql_and_values(
            db_backend,
            r#"
            WITH RECURSIVE descendants AS (
                SELECT id, is_folder, storage_file_id
                FROM user_files
                WHERE parent_id = ? AND user_id = ? AND deleted_at IS NULL
                UNION ALL
                SELECT u.id, u.is_folder, u.storage_file_id
                FROM user_files u
                INNER JOIN descendants d ON u.parent_id = d.id
                WHERE u.user_id = ? AND u.deleted_at IS NULL
            )
            SELECT
                COUNT(*) as total_items,
                CAST(COALESCE(SUM(s.size), 0) AS INTEGER) as total_size,
                COALESCE(SUM(CASE WHEN descendants.is_folder = 0 THEN 1 ELSE 0 END), 0) as file_count,
                COALESCE(SUM(CASE WHEN descendants.is_folder = 1 THEN 1 ELSE 0 END), 0) as folder_count
            FROM descendants
            LEFT JOIN storage_files s ON descendants.storage_file_id = s.id
            "#,
            [
                id.into(),
                claims.sub.clone().into(),
                claims.sub.clone().into(),
            ],
        )
    };

    let query_res = state.db.query_one(stmt).await.map_err(|e| {
        tracing::error!("Stats query error for user {}: {}", claims.sub, e);
        AppError::Internal(e.to_string())
    })?;

    if let Some(res) = query_res {
        let total_items = res.try_get::<i64>("", "total_items").unwrap_or(0);
        let total_size = res.try_get::<i64>("", "total_size").unwrap_or(0);
        let file_count = res.try_get::<i64>("", "file_count").unwrap_or(0);
        let folder_count = res.try_get::<i64>("", "folder_count").unwrap_or(0);

        Ok(Json(FolderStatsResponse {
            total_items: total_items as u64,
            total_size: total_size as u64,
            file_count: file_count as u64,
            folder_count: folder_count as u64,
        }))
    } else {
        Ok(Json(FolderStatsResponse {
            total_items: 0,
            total_size: 0,
            file_count: 0,
            folder_count: 0,
        }))
    }
}
