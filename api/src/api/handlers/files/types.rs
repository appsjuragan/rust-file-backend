use chrono::Utc;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use validator::Validate;

#[derive(Serialize, ToSchema)]
pub struct UploadResponse {
    pub file_id: String,
    pub filename: String,
    pub expires_at: Option<chrono::DateTime<Utc>>,
}

#[derive(Serialize, ToSchema)]
pub struct FileMetadataResponse {
    pub id: String,
    pub filename: String,
    pub size: Option<i64>,
    pub mime_type: Option<String>,
    pub is_folder: bool,
    pub parent_id: Option<String>,
    pub created_at: chrono::DateTime<Utc>,
    pub updated_at: chrono::DateTime<Utc>,
    pub expires_at: Option<chrono::DateTime<Utc>>,
    pub tags: Vec<String>,
    pub category: Option<String>,
    pub extra_metadata: Option<serde_json::Value>,
    pub scan_status: Option<String>,
    pub scan_result: Option<String>,
    pub hash: Option<String>,
    pub is_favorite: bool,
    pub has_thumbnail: bool,
    pub is_encrypted: bool,
    pub is_shared: bool,
    pub share_token: Option<String>,
    pub is_system: bool,
    pub is_locked: bool,
}

#[derive(Serialize, ToSchema)]
pub struct FolderTreeEntry {
    pub id: String,
    pub filename: String,
    pub parent_id: Option<String>,
    pub is_system: bool,
}

#[derive(Deserialize, ToSchema, Validate)]
pub struct PreCheckRequest {
    #[validate(length(min = 32, max = 32, message = "Invalid hash format"))]
    pub full_hash: String,
    #[validate(range(min = 1, message = "File size must be positive"))]
    pub size: i64,
    #[validate(length(max = 10000, message = "Too many chunk hashes"))]
    pub chunk_hashes: Option<Vec<ChunkHash>>,
}

#[derive(Serialize, ToSchema)]
pub struct PreCheckResponse {
    pub exists: bool,
    pub upload_token: Option<String>,
    pub file_id: Option<String>,
}

#[derive(Deserialize, Serialize, ToSchema, Clone)]
pub struct ChunkHash {
    pub offset: i64,
    pub size: i64,
    pub hash: String,
}

#[derive(Deserialize, Validate)]
pub struct ListFilesQuery {
    #[validate(length(max = 64, message = "Invalid parent_id"))]
    pub parent_id: Option<String>,
    #[validate(length(max = 256, message = "Search query cannot exceed 256 characters"))]
    pub search: Option<String>,
    #[validate(length(max = 128, message = "Tags filter cannot exceed 128 characters"))]
    pub tags: Option<String>, // Comma separated
    #[validate(length(max = 128, message = "Category filter cannot exceed 128 characters"))]
    pub category: Option<String>,
    pub start_date: Option<chrono::DateTime<Utc>>,
    pub end_date: Option<chrono::DateTime<Utc>>,
    #[validate(range(min = 0, message = "min_size must be non-negative"))]
    pub min_size: Option<i64>,
    #[validate(range(min = 0, message = "max_size must be non-negative"))]
    pub max_size: Option<i64>,
    pub regex: Option<bool>,
    pub wildcard: Option<bool>,
    pub similarity: Option<bool>,
    #[validate(range(min = 1, max = 1000, message = "limit must be between 1 and 1000"))]
    pub limit: Option<u64>,
    #[validate(range(max = 1000000, message = "offset too large"))]
    pub offset: Option<u64>,
    pub is_favorite: Option<bool>,
}

#[derive(Deserialize, ToSchema, Validate)]
pub struct CreateFolderRequest {
    #[validate(length(
        min = 1,
        max = 255,
        message = "Folder name must be between 1 and 255 characters"
    ))]
    pub name: String,
    pub parent_id: Option<String>,
}

#[derive(Deserialize, ToSchema, Validate)]
pub struct RenameRequest {
    #[validate(length(
        min = 1,
        max = 255,
        message = "Filename must be between 1 and 255 characters"
    ))]
    pub name: Option<String>,
    #[validate(length(max = 64, message = "Invalid parent_id"))]
    pub parent_id: Option<String>,
}

#[derive(Deserialize, ToSchema)]
pub struct LockUnlockRequest {
    pub passphrase: Option<String>,
}

#[derive(Deserialize, ToSchema, Validate)]
pub struct BulkDeleteRequest {
    #[validate(length(min = 1, max = 1000, message = "Maximum 1000 items per request"))]
    pub item_ids: Vec<String>,
}

#[derive(Deserialize, ToSchema, Validate)]
pub struct BulkMoveRequest {
    #[validate(length(min = 1, max = 1000, message = "Maximum 1000 items per request"))]
    pub item_ids: Vec<String>,
    pub parent_id: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct BulkMoveResponse {
    pub moved_count: usize,
}

#[derive(Deserialize, ToSchema, Validate)]
pub struct LinkFileRequest {
    #[validate(length(min = 1, max = 64, message = "Invalid storage_file_id"))]
    pub storage_file_id: String,
    #[validate(length(
        min = 1,
        max = 255,
        message = "Filename must be between 1 and 255 characters"
    ))]
    pub filename: String,
    #[validate(length(max = 64, message = "Invalid parent_id"))]
    pub parent_id: Option<String>,
    #[validate(range(
        min = 1,
        max = 8760,
        message = "expiration_hours must be between 1 and 8760"
    ))]
    pub expiration_hours: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub struct ZipEntry {
    pub name: String,
    pub size: u64,
    pub compressed_size: u64,
    pub is_dir: bool,
}

#[derive(Serialize, ToSchema)]
pub struct BulkDeleteResponse {
    pub deleted_count: usize,
}

#[derive(Serialize, ToSchema)]
pub struct BulkCopyResponse {
    pub copied_count: usize,
}

#[derive(Deserialize, ToSchema, Validate)]
pub struct BulkDownloadRequest {
    #[validate(length(min = 1, max = 1000, message = "Maximum 1000 items per request"))]
    pub item_ids: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub struct BulkDownloadResponse {
    pub archive_id: String,
}

#[derive(Serialize, ToSchema)]
pub struct ArchiveStatusResponse {
    pub id: String,
    pub status: String,
    pub filename: String,
    pub file_size: Option<i64>,
    pub error_message: Option<String>,
    pub ticket: Option<String>,
    pub url: Option<String>,
    pub expires_at: Option<chrono::DateTime<Utc>>,
}
