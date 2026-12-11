use async_trait::async_trait;
use diesel::QueryResult;
use diesel::{ExpressionMethods, OptionalExtension, QueryDsl, SelectableHelper};
use diesel_async::RunQueryDsl;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::DBPool;
use crate::DbPoolExt;
use crate::db::schema::magic_link_tokens as table;
use crate::models::magic_link_token::{MagicLinkToken, NewMagicLinkToken};

pub use crate::repositories::traits::magic_link_token_trait::IMagicLinkTokenRepository;

#[cfg(test)]
pub use crate::repositories::traits::magic_link_token_trait::MockIMagicLinkTokenRepository;

pub struct MagicLinkTokenRepository {
    db: DBPool,
}

impl MagicLinkTokenRepository {
    pub fn new(pool: DBPool) -> Self {
        Self { db: pool }
    }
}

#[async_trait]
impl IMagicLinkTokenRepository for MagicLinkTokenRepository {
    async fn create(&self, item: &NewMagicLinkToken) -> QueryResult<MagicLinkToken> {
        let item = item.clone();
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    diesel::insert_into(table::table)
                        .values(item)
                        .returning(MagicLinkToken::as_returning())
                        .get_result(conn)
                        .await
                })
            })
            .await
    }

    async fn find_by_digest(&self, token_digest: &str) -> QueryResult<Option<MagicLinkToken>> {
        let digest = token_digest.to_string();
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    table::table
                        .filter(table::token_digest.eq(digest))
                        .select(MagicLinkToken::as_select())
                        .first::<MagicLinkToken>(conn)
                        .await
                        .optional()
                })
            })
            .await
    }

    /// Claim the token for consumption.
    ///
    /// The claim filters on `consumed_at IS NULL`, so the affected-row count
    /// is the race verdict: one row means this request consumed the token,
    /// zero means a concurrent verification did it first and the caller must
    /// not issue a session. A bare update would consume an already-consumed
    /// row again and report success to both requests.
    async fn mark_consumed(&self, id: &Uuid) -> QueryResult<usize> {
        let id = *id;
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    diesel::update(table::table.find(id).filter(table::consumed_at.is_null()))
                        .set(table::consumed_at.eq(OffsetDateTime::now_utc()))
                        .execute(conn)
                        .await
                })
            })
            .await
    }

    async fn delete_expired(&self) -> QueryResult<usize> {
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    diesel::delete(
                        table::table.filter(table::expires_at.lt(OffsetDateTime::now_utc())),
                    )
                    .execute(conn)
                    .await
                })
            })
            .await
    }

    async fn delete_unconsumed_for_user(&self, user_id: &Uuid) -> QueryResult<usize> {
        let user_id = *user_id;
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    diesel::delete(
                        table::table
                            .filter(table::user_id.eq(user_id))
                            .filter(table::consumed_at.is_null()),
                    )
                    .execute(conn)
                    .await
                })
            })
            .await
    }
}
