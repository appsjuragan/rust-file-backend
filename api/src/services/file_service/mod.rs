use crate::api::error::AppError;
use crate::config::SecurityConfig;
use crate::entities::{prelude::*, user_files};
use crate::services::{scanner::VirusScanner, storage::StorageService};
use sea_orm::{DatabaseConnection, EntityTrait};
use std::collections::HashSet;
use std::sync::Arc;

pub mod archive;
pub mod bulk;
pub mod delete;
pub mod metadata;
pub mod types;
pub mod upload;

pub use types::StagedFile;

pub struct FileService {
    db: DatabaseConnection,
    storage: Arc<dyn StorageService>,
    scanner: Arc<dyn VirusScanner>,
    config: SecurityConfig,
    bulk_lock: crate::utils::keyed_mutex::KeyedMutex,
}

impl FileService {
    pub fn new(
        db: DatabaseConnection,
        storage: Arc<dyn StorageService>,
        scanner: Arc<dyn VirusScanner>,
        config: SecurityConfig,
    ) -> Self {
        Self {
            db,
            storage,
            scanner,
            config,
            bulk_lock: crate::utils::keyed_mutex::KeyedMutex::new(),
        }
    }
}

/// Return `true` if any ancestor folder of `item` has `is_locked == true`.
pub async fn has_locked_ancestor(
    db: &DatabaseConnection,
    item: &user_files::Model,
) -> Result<bool, AppError> {
    let mut current_parent = item.parent_id.clone();
    let mut visited = HashSet::new();
    visited.insert(item.id.clone());

    let mut depth = 0;
    while let Some(pid) = current_parent {
        if pid.is_empty() || depth >= 32 || !visited.insert(pid.clone()) {
            break;
        }
        let Some(parent) = UserFiles::find_by_id(&pid).one(db).await? else {
            break;
        };
        if parent.is_locked {
            return Ok(true);
        }
        current_parent = parent.parent_id;
        depth += 1;
    }

    Ok(false)
}

/// Check if an item or any of its ancestor folders is locked.
/// Returns `Ok(())` when unlocked, or `AppError::Locked` (HTTP 423) if locked.
pub async fn ensure_item_unlocked(
    db: &DatabaseConnection,
    item: &user_files::Model,
) -> Result<(), AppError> {
    if item.is_locked {
        return Err(AppError::Locked(
            "Item is locked. Unlock it first to access.".to_string(),
        ));
    }

    if has_locked_ancestor(db, item).await? {
        return Err(AppError::Locked(
            "Parent folder is locked. Unlock it first to access.".to_string(),
        ));
    }

    Ok(())
}
