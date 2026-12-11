#![allow(dead_code)]

use async_trait::async_trait;
use diesel::QueryResult;
use uuid::Uuid;

use crate::models::api_key::{ApiKey, NewApiKey};

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait IApiKeyRepository: Send + Sync {
    async fn create(&self, item: &NewApiKey) -> QueryResult<ApiKey>;

    /// The key stored under `digest`, only when it is neither revoked nor
    /// expired.
    async fn find_valid_by_digest(&self, digest: &str) -> QueryResult<Option<ApiKey>>;

    /// Revoke every still-valid key carrying `label`; returns how many.
    async fn revoke_by_label(&self, label: &str) -> QueryResult<usize>;

    /// Stamp `last_used_at` on the key (usage telemetry for rotation audits).
    async fn touch_last_used(&self, id: &Uuid) -> QueryResult<usize>;
}
