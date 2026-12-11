//! Integration tests for the refresh-token cleanup binary.
//!
//! The binary runs as a subprocess against the test database: expired
//! tokens, long-revoked tokens and per-user excess valid tokens are
//! removed in batches, and a production-like environment is refused
//! unless the operator opted in explicitly.
//!
//! Prerequisites:
//! - Postgres running at DATABASE_URL_TEST
//! - Migrations applied: `diesel migration run --database-url $DATABASE_URL_TEST`

use std::process::Command;

use diesel::prelude::*;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

fn database_url() -> String {
    std::env::var("DATABASE_URL_TEST")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/test_db".to_string())
}

fn insert_token(
    conn: &mut PgConnection,
    user_id: Uuid,
    expires_at: OffsetDateTime,
    revoked_at: Option<OffsetDateTime>,
) {
    diesel::insert_into(backend::db::schema::refresh_tokens::table)
        .values((
            backend::db::schema::refresh_tokens::id.eq(Uuid::new_v4()),
            backend::db::schema::refresh_tokens::user_id.eq(user_id),
            backend::db::schema::refresh_tokens::token_hash.eq(format!("hash-{}", Uuid::new_v4())),
            backend::db::schema::refresh_tokens::expires_at.eq(expires_at),
            backend::db::schema::refresh_tokens::revoked_at.eq(revoked_at),
            backend::db::schema::refresh_tokens::created_at.eq(OffsetDateTime::now_utc()),
            backend::db::schema::refresh_tokens::updated_at.eq(OffsetDateTime::now_utc()),
        ))
        .execute(conn)
        .expect("token insert failed");
}

fn token_count(conn: &mut PgConnection, user_id: Uuid) -> i64 {
    backend::db::schema::refresh_tokens::table
        .filter(backend::db::schema::refresh_tokens::user_id.eq(user_id))
        .count()
        .get_result(conn)
        .expect("token count failed")
}

fn run_cleanup(environment: &str, allow_production: bool) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cleanup_refresh_tokens"));
    command
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("DATABASE_URL", database_url())
        .env("ENVIRONMENT", environment)
        .env_remove("CLEANUP_ALLOW_IN_PRODUCTION");
    if allow_production {
        command.env("CLEANUP_ALLOW_IN_PRODUCTION", "true");
    }
    command.output().expect("cleanup binary spawns")
}

#[test]
fn cleanup_removes_expired_magic_link_tokens() {
    let mut conn = PgConnection::establish(&database_url()).expect("sync test connection");
    let now = OffsetDateTime::now_utc();

    let blind_index: Vec<u8> = Uuid::new_v4().into_bytes().repeat(2);
    let user_id: Uuid = diesel::insert_into(backend::db::schema::users::table)
        .values((
            backend::db::schema::users::email_blind_index.eq(blind_index),
            backend::db::schema::users::email_encrypted.eq(vec![9u8; 16]),
            backend::db::schema::users::encryption_key_version.eq(1),
            backend::db::schema::users::encrypted_password.eq("fixture-password-hash"),
        ))
        .returning(backend::db::schema::users::id)
        .get_result(&mut conn)
        .expect("user insert failed");

    let mut insert_magic = |expires_at: OffsetDateTime, consumed_at: Option<OffsetDateTime>| {
        diesel::insert_into(backend::db::schema::magic_link_tokens::table)
            .values((
                backend::db::schema::magic_link_tokens::id.eq(Uuid::new_v4()),
                backend::db::schema::magic_link_tokens::user_id.eq(user_id),
                backend::db::schema::magic_link_tokens::token_digest
                    .eq(format!("digest-{}", Uuid::new_v4())),
                backend::db::schema::magic_link_tokens::expires_at.eq(expires_at),
                backend::db::schema::magic_link_tokens::consumed_at.eq(consumed_at),
                backend::db::schema::magic_link_tokens::created_at.eq(now),
            ))
            .execute(&mut conn)
            .expect("magic token insert failed");
    };

    insert_magic(now - Duration::minutes(5), None);
    insert_magic(
        now - Duration::minutes(5),
        Some(now - Duration::minutes(10)),
    );
    insert_magic(now + Duration::minutes(10), None);

    let magic_count = |conn: &mut PgConnection| -> i64 {
        backend::db::schema::magic_link_tokens::table
            .filter(backend::db::schema::magic_link_tokens::user_id.eq(user_id))
            .count()
            .get_result(conn)
            .expect("magic token count failed")
    };
    assert_eq!(magic_count(&mut conn), 3);

    let output = run_cleanup("production", true);
    assert!(
        output.status.success(),
        "cleanup with the production opt-in runs: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        magic_count(&mut conn),
        1,
        "expired magic-link tokens (consumed or not) are gone, the live one stays"
    );

    diesel::delete(
        backend::db::schema::magic_link_tokens::table
            .filter(backend::db::schema::magic_link_tokens::user_id.eq(user_id)),
    )
    .execute(&mut conn)
    .expect("magic token cleanup");
    diesel::delete(backend::db::schema::users::table.find(user_id))
        .execute(&mut conn)
        .expect("user cleanup");
}

#[test]
fn cleanup_removes_expired_revoked_and_excess_tokens() {
    let mut conn = PgConnection::establish(&database_url()).expect("sync test connection");
    let now = OffsetDateTime::now_utc();

    let user_id: Uuid = diesel::insert_into(backend::db::schema::users::table)
        .values((
            backend::db::schema::users::email_blind_index.eq(vec![7u8; 32]),
            backend::db::schema::users::email_encrypted.eq(vec![9u8; 16]),
            backend::db::schema::users::encryption_key_version.eq(1),
            backend::db::schema::users::encrypted_password.eq("fixture-password-hash"),
        ))
        .returning(backend::db::schema::users::id)
        .get_result(&mut conn)
        .expect("user insert failed");

    // Two expired, one revoked long ago, seven still valid: the cleanup
    // keeps only the five most recent valid tokens.
    insert_token(&mut conn, user_id, now - Duration::days(2), None);
    insert_token(&mut conn, user_id, now - Duration::days(1), None);
    insert_token(
        &mut conn,
        user_id,
        now + Duration::days(30),
        Some(now - Duration::days(40)),
    );
    for day in 1..=7 {
        insert_token(&mut conn, user_id, now + Duration::days(day), None);
    }
    assert_eq!(token_count(&mut conn, user_id), 10);

    // Production-like without the explicit opt-in: refused, nothing deleted.
    let refused = run_cleanup("production", false);
    assert!(
        !refused.status.success(),
        "cleanup must refuse a production-like environment by default: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(token_count(&mut conn, user_id), 10);

    // The deliberate scheduled job opts in and cleans up.
    let allowed = run_cleanup("production", true);
    assert!(
        allowed.status.success(),
        "cleanup with the production opt-in runs: {}",
        String::from_utf8_lossy(&allowed.stderr)
    );
    assert_eq!(
        token_count(&mut conn, user_id),
        5,
        "expired, long-revoked and excess valid tokens are gone"
    );

    diesel::delete(
        backend::db::schema::refresh_tokens::table
            .filter(backend::db::schema::refresh_tokens::user_id.eq(user_id)),
    )
    .execute(&mut conn)
    .expect("token cleanup");
    diesel::delete(backend::db::schema::users::table.find(user_id))
        .execute(&mut conn)
        .expect("user cleanup");
}
