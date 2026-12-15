use kellnr_entity::{doc_queue, user, webhook_queue};
use kellnr_migration::iden::CrateMetaIden;
use sea_orm::{EntityTrait, PaginatorTrait};

use super::Database;
use crate::error::DbError;
use crate::metrics_snapshot::{MetricsSnapshot, OriginTotals};
use crate::provider::DbResult;

impl Database {
    pub(super) async fn get_metrics_snapshot(&self) -> DbResult<MetricsSnapshot> {
        Ok(MetricsSnapshot {
            kellnr: OriginTotals {
                crates: self.get_total_unique_crates().await?,
                versions: self.get_total_crate_versions().await?,
                downloads: self.get_total_downloads().await?,
            },
            cratesio: OriginTotals {
                crates: self.get_total_unique_cached_crates().await?,
                versions: self.get_total_cached_crate_versions().await?,
                downloads: self.get_total_cached_downloads().await?,
            },
            crates_size_bytes: self
                .sum(
                    CrateMetaIden::Table,
                    CrateMetaIden::Size,
                    DbError::FailedToSumCrateSizes,
                )
                .await?,
            doc_queue_length: doc_queue::Entity::find().count(&self.db_con).await?,
            webhook_queue_length: webhook_queue::Entity::find().count(&self.db_con).await?,
            users: user::Entity::find().count(&self.db_con).await?,
        })
    }
}
