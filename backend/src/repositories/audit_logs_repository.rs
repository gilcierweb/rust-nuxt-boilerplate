use diesel::{ExpressionMethods, OptionalExtension, QueryDsl, SelectableHelper};
use diesel_async::RunQueryDsl;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::DBPool;
use crate::DbPoolExt;
use crate::db::functions::matches_fragment;
use crate::db::schema::audit_logs as audit_logs_table;
use crate::models::audit_log::{AuditLog, NewAuditLog};
pub use crate::repositories::traits::audit_logs_trait::IAuditLogRepository;
use crate::services::audit_log_service::{compute_anchor_hmac, compute_audit_log_hash};
use crate::utils::pagination::{ListParams, PaginatedResponse, PaginationParams};

pub struct AuditLogsRepository {
    db: DBPool,
    anchor_secret: Option<String>,
}

impl AuditLogsRepository {
    pub fn new(pool: DBPool) -> Self {
        Self {
            db: pool,
            anchor_secret: None,
        }
    }

    /// The application secret every new entry is HMAC-anchored with. An
    /// empty secret never installs: an empty HMAC key is public knowledge.
    pub fn with_anchor_secret(mut self, secret: String) -> Self {
        if !secret.trim().is_empty() {
            self.anchor_secret = Some(secret);
        }
        self
    }
}

#[cfg(test)]
pub use crate::repositories::traits::audit_logs_trait::MockIAuditLogRepository;

#[async_trait::async_trait]
impl IAuditLogRepository for AuditLogsRepository {
    async fn all(&self) -> diesel::QueryResult<Vec<AuditLog>> {
        self.db
            .run(|conn| {
                Box::pin(async move {
                    audit_logs_table::table
                        .order(audit_logs_table::created_at.desc())
                        .load::<AuditLog>(conn)
                        .await
                })
            })
            .await
    }

    async fn find(&self, id: &Uuid) -> diesel::QueryResult<AuditLog> {
        let id = *id;
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    audit_logs_table::table
                        .find(id)
                        .first::<AuditLog>(conn)
                        .await
                })
            })
            .await
    }

    async fn create(&self, item: &NewAuditLog) -> diesel::QueryResult<AuditLog> {
        let item = item.clone();
        let anchor_secret = self.anchor_secret.clone();
        self.db
            .run_transaction(move |conn| {
                Box::pin(async move {
                    // Serialize chain extension across every writer: two
                    // concurrent creates must not read the same prev_hash
                    // and fork the chain. (No typed Diesel equivalent for
                    // advisory locks, hence the one raw statement; the
                    // lock is transaction-scoped and dies with the commit.)
                    diesel::sql_query("SELECT pg_advisory_xact_lock(hashtext('audit_logs_chain'))")
                        .execute(conn)
                        .await?;

                    // Get the previous log's hash for chaining. The chain
                    // order is (created_at, id), so the tail is its maximum.
                    let prev: Option<(String, OffsetDateTime, Option<String>)> =
                        audit_logs_table::table
                            .order((
                                audit_logs_table::created_at.desc(),
                                audit_logs_table::id.desc(),
                            ))
                            .select((
                                audit_logs_table::hash,
                                audit_logs_table::created_at,
                                audit_logs_table::anchor_hmac,
                            ))
                            .first::<(String, OffsetDateTime, Option<String>)>(conn)
                            .await
                            .optional()?;
                    let prev_hash = prev
                        .as_ref()
                        .map(|(hash, _created_at, _anchor)| hash.clone());
                    let prev_anchor = prev
                        .as_ref()
                        .and_then(|(_hash, _created_at, anchor)| anchor.clone());

                    // Compute hash for this entry
                    let (prev_hash_str, hash) = compute_audit_log_hash(&item, prev_hash.as_deref());

                    // Create new item with hash chain. created_at must grow
                    // strictly along the chain: the DB default is the
                    // transaction-start NOW(), which can predate the
                    // predecessor's timestamp when this transaction waited
                    // on the lock, and verification walks (created_at, id).
                    let now_ts = OffsetDateTime::now_utc();
                    let created_at = prev
                        .as_ref()
                        .map(|(_prev_hash, prev_created_at, _anchor)| *prev_created_at)
                        .filter(|prev_created_at| now_ts <= *prev_created_at)
                        .map_or(now_ts, |prev_created_at| {
                            prev_created_at + Duration::microseconds(1)
                        });

                    let mut new_item = item;
                    new_item.prev_hash = prev_hash_str;
                    // Anchor only on an anchored prefix: behind an
                    // unanchored predecessor the correct prev anchor does
                    // not exist yet, so the row stays NULL for the backfill
                    // to fill in chain order instead of chaining to "".
                    new_item.anchor_hmac = anchor_secret.as_ref().and_then(|secret| {
                        if prev.is_some() && prev_anchor.is_none() {
                            None
                        } else {
                            Some(compute_anchor_hmac(
                                secret,
                                prev_anchor.as_deref(),
                                &hash,
                                &created_at,
                            ))
                        }
                    });
                    new_item.hash = hash;

                    diesel::insert_into(audit_logs_table::table)
                        .values((&new_item, audit_logs_table::created_at.eq(created_at)))
                        .returning(AuditLog::as_returning())
                        .get_result(conn)
                        .await
                })
            })
            .await
    }

    async fn find_latest_hash(&self) -> diesel::QueryResult<Option<String>> {
        self.db
            .run(|conn| {
                Box::pin(async move {
                    audit_logs_table::table
                        .order((
                            audit_logs_table::created_at.desc(),
                            audit_logs_table::id.desc(),
                        ))
                        .select(audit_logs_table::hash)
                        .first::<String>(conn)
                        .await
                        .optional()
                })
            })
            .await
    }

    async fn find_batch_ordered_by_created_at(
        &self,
        cursor: Option<(time::OffsetDateTime, Uuid)>,
        limit: i64,
    ) -> diesel::QueryResult<Vec<AuditLog>> {
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    use diesel::BoolExpressionMethods;

                    // (created_at, id) is the chain order: timestamps tie
                    // within one transaction timestamp, and a cursor on
                    // either column alone skips or revisits rows.
                    let mut query = audit_logs_table::table
                        .order_by((
                            audit_logs_table::created_at.asc(),
                            audit_logs_table::id.asc(),
                        ))
                        .into_boxed();

                    if let Some((cursor_created_at, cursor_id)) = cursor {
                        query = query.filter(
                            audit_logs_table::created_at.gt(cursor_created_at).or(
                                audit_logs_table::created_at
                                    .eq(cursor_created_at)
                                    .and(audit_logs_table::id.gt(cursor_id)),
                            ),
                        );
                    }

                    query.limit(limit).load::<AuditLog>(conn).await
                })
            })
            .await
    }

    async fn list_paginated(
        &self,
        params: &PaginationParams,
        search: Option<String>,
    ) -> diesel::QueryResult<PaginatedResponse<AuditLog>> {
        use diesel::BoolExpressionMethods;
        use diesel::expression_methods::NullableExpressionMethods;

        let list_params = ListParams::from(params.clone());
        let search = search
            .map(|value| value.trim().to_lowercase())
            .filter(|value| !value.is_empty());

        self.db
            .run(move |conn| {
                let search = search.clone();
                Box::pin(async move {
                    // The log is append only and grows without bound, so the
                    // filter and the order run in the database: the count and
                    // the page are two statements.
                    let pattern = search.map(|term| format!("%{term}%"));
                    let matches = |pattern: &Option<String>| {
                        pattern.as_ref().map(|pattern| {
                            matches_fragment(audit_logs_table::action.nullable(), pattern).or(
                                matches_fragment(
                                    audit_logs_table::resource_type.nullable(),
                                    pattern,
                                ),
                            )
                        })
                    };

                    let total: i64 = {
                        let mut query = audit_logs_table::table.into_boxed();
                        if let Some(predicate) = matches(&pattern) {
                            query = query.filter(predicate);
                        }
                        query.count().get_result(conn).await?
                    };

                    let mut query = audit_logs_table::table.into_boxed();
                    if let Some(predicate) = matches(&pattern) {
                        query = query.filter(predicate);
                    }

                    // The allowlist of the handler already refused anything
                    // outside the list, so this branch only picks the column.
                    let descending = list_params.sort_dir.as_deref() == Some("desc");
                    query = match list_params.sort_by.as_deref() {
                        Some("action") if descending => {
                            query.order_by(audit_logs_table::action.desc())
                        },
                        Some("action") => query.order_by(audit_logs_table::action.asc()),
                        Some("resource_type") if descending => {
                            query.order_by(audit_logs_table::resource_type.desc())
                        },
                        Some("resource_type") => {
                            query.order_by(audit_logs_table::resource_type.asc())
                        },
                        _ if descending => query.order_by(audit_logs_table::created_at.desc()),
                        _ => query.order_by(audit_logs_table::created_at.asc()),
                    };

                    let data = query
                        .select(AuditLog::as_select())
                        .limit(list_params.limit())
                        .offset(list_params.offset())
                        .load::<AuditLog>(conn)
                        .await?;

                    Ok(PaginatedResponse::new(
                        data,
                        total,
                        list_params.page,
                        list_params.per_page,
                    ))
                })
            })
            .await
    }
}
