use diesel::{
    BoolExpressionMethods, ExpressionMethods, OptionalExtension, QueryDsl, SelectableHelper,
};
use diesel_async::RunQueryDsl;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::DBPool;
use crate::DbPoolExt;
use crate::db::schema::api_keys as api_keys_table;
use crate::models::api_key::{ApiKey, NewApiKey};
pub use crate::repositories::traits::api_keys_trait::IApiKeyRepository;

pub struct ApiKeysRepository {
    db: DBPool,
}

impl ApiKeysRepository {
    pub fn new(pool: DBPool) -> Self {
        Self { db: pool }
    }
}

#[async_trait::async_trait]
impl IApiKeyRepository for ApiKeysRepository {
    async fn create(&self, item: &NewApiKey) -> diesel::QueryResult<ApiKey> {
        let item = item.clone();
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    diesel::insert_into(api_keys_table::table)
                        .values(&item)
                        .returning(ApiKey::as_returning())
                        .get_result(conn)
                        .await
                })
            })
            .await
    }

    async fn find_valid_by_digest(&self, digest: &str) -> diesel::QueryResult<Option<ApiKey>> {
        let digest = digest.to_string();
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    let now = OffsetDateTime::now_utc();
                    api_keys_table::table
                        .filter(api_keys_table::key_digest.eq(&digest))
                        .filter(api_keys_table::revoked_at.is_null())
                        .filter(
                            api_keys_table::expires_at
                                .is_null()
                                .or(api_keys_table::expires_at.gt(now)),
                        )
                        .select(ApiKey::as_select())
                        .first(conn)
                        .await
                        .optional()
                })
            })
            .await
    }

    async fn revoke_by_label(&self, label: &str) -> diesel::QueryResult<usize> {
        let label = label.to_string();
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    let now = OffsetDateTime::now_utc();
                    diesel::update(
                        api_keys_table::table
                            .filter(api_keys_table::label.eq(&label))
                            .filter(api_keys_table::revoked_at.is_null()),
                    )
                    .set((
                        api_keys_table::revoked_at.eq(Some(now)),
                        api_keys_table::updated_at.eq(now),
                    ))
                    .execute(conn)
                    .await
                })
            })
            .await
    }

    async fn touch_last_used(&self, id: &Uuid) -> diesel::QueryResult<usize> {
        let id = *id;
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    let now = OffsetDateTime::now_utc();
                    diesel::update(api_keys_table::table.find(id))
                        .set((
                            api_keys_table::last_used_at.eq(Some(now)),
                            api_keys_table::updated_at.eq(now),
                        ))
                        .execute(conn)
                        .await
                })
            })
            .await
    }
}

#[cfg(test)]
pub use crate::repositories::traits::api_keys_trait::MockIApiKeyRepository;
