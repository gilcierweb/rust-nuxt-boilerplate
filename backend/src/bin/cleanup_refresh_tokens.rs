//! Refresh Token Cleanup Binary
//!
//! This binary cleans up expired and revoked refresh tokens from the database.
//! Run periodically (e.g., daily via cron) to prevent the refresh_tokens table
//! from growing unbounded with expired/revoked tokens.
//!
//! Deletions run in bounded batches under a statement timeout, so a large
//! table cannot hold locks long enough to stall the application. The job
//! refuses to run in a production-like environment unless the operator
//! opted in with `CLEANUP_ALLOW_IN_PRODUCTION=true` (the scheduled compose
//! service sets it deliberately).
//!
//! Usage: cargo run --bin cleanup_refresh_tokens

use std::env;

use backend::config::app_config::Environment;
use diesel::prelude::*;
use diesel::r2d2::{ConnectionManager, Pool};
use diesel::{PgConnection, sql_query};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

#[path = "../db/schema.rs"]
mod schema;

use self::schema::{magic_link_tokens, refresh_tokens, users};

type CleanupResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const BATCH_SIZE: i64 = 1_000;
const KEEP_VALID_PER_USER: i64 = 5;

/// Delete the ids each batch selects, until a batch comes back short, so
/// no single statement scans or locks the whole backlog at once. The
/// delete step is a closure because each table deletes by its own ids.
fn delete_in_batches<F, G>(
    conn: &mut PgConnection,
    label: &str,
    mut select_batch: F,
    mut delete_batch: G,
) -> CleanupResult<usize>
where
    F: FnMut(&mut PgConnection) -> QueryResult<Vec<Uuid>>,
    G: FnMut(&mut PgConnection, &[Uuid]) -> QueryResult<usize>,
{
    let mut total = 0usize;
    loop {
        let ids = select_batch(conn)?;
        if ids.is_empty() {
            break;
        }
        let deleted = delete_batch(conn, &ids)?;
        total += deleted;
        println!("  {label}: deleted batch of {deleted}");
        if deleted < BATCH_SIZE as usize {
            break;
        }
    }
    Ok(total)
}

fn main() -> CleanupResult<()> {
    // Initialize logging
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt::init();

    // Deleting tokens is destructive maintenance: an accidental run
    // against a production database must not happen just because the
    // binary is reachable. The scheduled job opts in explicitly.
    let environment = Environment::from_env_str(&env::var("ENVIRONMENT").unwrap_or_default());
    let allow_production = env::var("CLEANUP_ALLOW_IN_PRODUCTION")
        .map(|value| value.trim() == "true")
        .unwrap_or(false);
    if environment.is_production_like() && !allow_production {
        return Err(
            "refusing to run refresh-token cleanup in a production-like environment \
             without CLEANUP_ALLOW_IN_PRODUCTION=true"
                .into(),
        );
    }

    // The URL is required: a hardcoded fallback with credentials in it would
    // point a maintenance job at whichever database the binary happened to be
    // compiled against, instead of the one the operator meant.
    let database_url = env::var("DATABASE_URL")
        .map_err(|_| "DATABASE_URL is not set: the cleanup job refuses to guess a database")?;

    let manager = ConnectionManager::<PgConnection>::new(database_url);
    let pool = Pool::builder().max_size(1).build(manager)?;
    let mut conn = pool.get()?;

    // Keep every statement short: a batch that cannot finish inside the
    // timeout fails the job instead of blocking application writes. (The
    // one raw statement: Diesel has no typed session SET.)
    sql_query("SET statement_timeout TO '30s'").execute(&mut conn)?;

    let now = OffsetDateTime::now_utc();
    println!("Starting refresh token cleanup at {now}");

    let deleted_expired = delete_in_batches(
        &mut conn,
        "expired tokens",
        |conn| {
            refresh_tokens::table
                .select(refresh_tokens::id)
                .filter(refresh_tokens::expires_at.lt(now))
                .limit(BATCH_SIZE)
                .load(conn)
        },
        |conn, ids| {
            diesel::delete(refresh_tokens::table.filter(refresh_tokens::id.eq_any(ids)))
                .execute(conn)
        },
    )?;

    let thirty_days_ago = now - Duration::days(30);
    let deleted_revoked = delete_in_batches(
        &mut conn,
        "revoked tokens",
        |conn| {
            refresh_tokens::table
                .select(refresh_tokens::id)
                .filter(refresh_tokens::revoked_at.is_not_null())
                .filter(refresh_tokens::revoked_at.lt(thirty_days_ago))
                .limit(BATCH_SIZE)
                .load(conn)
        },
        |conn, ids| {
            diesel::delete(refresh_tokens::table.filter(refresh_tokens::id.eq_any(ids)))
                .execute(conn)
        },
    )?;

    // Keep only the most recent valid tokens per user: each round takes
    // one offending user and deletes its oldest excess slice.
    let deleted_per_user = delete_in_batches(
        &mut conn,
        "excess valid tokens",
        |conn| {
            let offending_user: Result<Uuid, diesel::result::Error> = refresh_tokens::table
                .select(refresh_tokens::user_id)
                .filter(refresh_tokens::revoked_at.is_null())
                .filter(refresh_tokens::expires_at.gt(now))
                .group_by(refresh_tokens::user_id)
                .having(diesel::dsl::count(refresh_tokens::id).gt(KEEP_VALID_PER_USER))
                .limit(1)
                .first(conn);
            match offending_user {
                Ok(user_id) => refresh_tokens::table
                    .select(refresh_tokens::id)
                    .filter(refresh_tokens::user_id.eq(user_id))
                    .filter(refresh_tokens::revoked_at.is_null())
                    .filter(refresh_tokens::expires_at.gt(now))
                    .order_by(refresh_tokens::expires_at.desc())
                    .offset(KEEP_VALID_PER_USER)
                    .limit(BATCH_SIZE)
                    .load(conn),
                Err(diesel::result::Error::NotFound) => Ok(Vec::new()),
                Err(error) => Err(error),
            }
        },
        |conn, ids| {
            diesel::delete(refresh_tokens::table.filter(refresh_tokens::id.eq_any(ids)))
                .execute(conn)
        },
    )?;

    // Expired magic-link tokens (consumed or not) carry no further use
    // once past expiry; without this sweep they accumulate forever.
    let deleted_magic = delete_in_batches(
        &mut conn,
        "expired magic-link tokens",
        |conn| {
            magic_link_tokens::table
                .select(magic_link_tokens::id)
                .filter(magic_link_tokens::expires_at.lt(now))
                .limit(BATCH_SIZE)
                .load(conn)
        },
        |conn, ids| {
            diesel::delete(magic_link_tokens::table.filter(magic_link_tokens::id.eq_any(ids)))
                .execute(conn)
        },
    )?;

    // Pending (never enabled) TOTP setups older than a week are abandoned
    // by definition: the secret was shown once and never confirmed, so it
    // must not sit in the row forever. Enabled secrets are never touched.
    let pending_cutoff = now - Duration::days(7);
    let mut cleared_pending = 0usize;
    loop {
        let ids: Vec<Uuid> = users::table
            .select(users::id)
            .filter(users::otp_secret.is_not_null())
            .filter(users::otp_enabled_at.is_null())
            .filter(users::updated_at.lt(pending_cutoff))
            .limit(BATCH_SIZE)
            .load(&mut conn)?;
        if ids.is_empty() {
            break;
        }
        let cleared = diesel::update(users::table.filter(users::id.eq_any(&ids)))
            .set((
                users::otp_secret.eq(None::<String>),
                users::updated_at.eq(now),
            ))
            .execute(&mut conn)?;
        cleared_pending += cleared;
        println!("  abandoned pending TOTP secrets: cleared batch of {cleared}");
        if cleared < BATCH_SIZE as usize {
            break;
        }
    }

    let total =
        deleted_expired + deleted_revoked + deleted_per_user + deleted_magic + cleared_pending;
    println!("Cleanup complete: {total} total rows removed");

    Ok(())
}
