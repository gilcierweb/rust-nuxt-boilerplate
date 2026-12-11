//! Integration tests for the audit-log hash chain: concurrent creation
//! must not fork the chain, batched verification must follow the full
//! (created_at, id) order, and legacy rows with empty hashes can be
//! backfilled by the maintenance binary.
//!
//! Prerequisites:
//! - Postgres running at DATABASE_URL_TEST
//! - Migrations applied: `diesel migration run --database-url $DATABASE_URL_TEST`

use std::process::Command;
use std::sync::Arc;

use deadpool::managed::Pool;
use diesel::prelude::*;
use diesel_async::AsyncPgConnection;
use diesel_async::pooled_connection::AsyncDieselConnectionManager;
use serde_json::json;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use backend::db::schema::audit_logs;
use backend::models::audit_log::NewAuditLog;
use backend::repositories::audit_logs_repository::{AuditLogsRepository, IAuditLogRepository};
use backend::services::audit_log_service::{
    compute_audit_log_hash, verify_audit_log_chain_batched,
};

fn database_url() -> String {
    std::env::var("DATABASE_URL_TEST")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/test_db".to_string())
}

/// Suites share one database: these tests assert on the whole-table
/// chain, so each one starts from an empty audit log.
fn clear_audit_logs() {
    let mut conn = PgConnection::establish(&database_url()).expect("sync test connection");
    diesel::delete(audit_logs::table)
        .execute(&mut conn)
        .expect("audit log cleanup failed");
}

fn test_pool() -> Pool<AsyncDieselConnectionManager<AsyncPgConnection>> {
    let manager = AsyncDieselConnectionManager::<AsyncPgConnection>::new(database_url());
    Pool::builder(manager)
        .max_size(16)
        .build()
        .expect("Failed to create pool")
}

fn sample_item(action: &str) -> NewAuditLog {
    NewAuditLog {
        actor_user_id: None,
        actor_role_snapshot: None,
        action: action.to_string(),
        resource_type: "user".to_string(),
        resource_id: None,
        ip_address: None,
        user_agent: None,
        request_id: None,
        changes: json!({}),
        metadata: json!({}),
        prev_hash: None,
        hash: String::new(),
        anchor_hmac: None,
    }
}

/// Inserts one row with an explicit id/timestamp and precomputed chain
/// columns, bypassing the repository's own chaining.
fn insert_chained_row(
    conn: &mut PgConnection,
    id: Uuid,
    created_at: OffsetDateTime,
    item: &NewAuditLog,
) {
    diesel::insert_into(audit_logs::table)
        .values((
            audit_logs::id.eq(id),
            audit_logs::actor_user_id.eq(item.actor_user_id),
            audit_logs::actor_role_snapshot.eq(&item.actor_role_snapshot),
            audit_logs::action.eq(&item.action),
            audit_logs::resource_type.eq(&item.resource_type),
            audit_logs::resource_id.eq(item.resource_id),
            audit_logs::ip_address.eq(item.ip_address),
            audit_logs::user_agent.eq(&item.user_agent),
            audit_logs::request_id.eq(item.request_id),
            audit_logs::changes.eq(&item.changes),
            audit_logs::metadata.eq(&item.metadata),
            audit_logs::prev_hash.eq(&item.prev_hash),
            audit_logs::hash.eq(&item.hash),
            audit_logs::created_at.eq(created_at),
        ))
        .execute(conn)
        .expect("chained row insert failed");
}

#[actix_web::test]
async fn concurrent_creates_do_not_fork_the_chain() {
    clear_audit_logs();
    let repo = Arc::new(AuditLogsRepository::new(test_pool()));
    let items: Vec<NewAuditLog> = (0..12)
        .map(|index| sample_item(&format!("concurrent-{index}")))
        .collect();

    let results = futures::future::join_all(items.iter().map(|item| repo.create(item))).await;
    for result in results {
        result.expect("concurrent create succeeds");
    }

    let verified = verify_audit_log_chain_batched(repo.as_ref(), None)
        .await
        .expect("the chain verifies after concurrent creates");
    assert_eq!(verified, 12);
}

#[actix_web::test]
async fn batched_verification_follows_timestamp_then_id_order() {
    clear_audit_logs();
    let mut conn = PgConnection::establish(&database_url()).expect("sync test connection");
    let created_at = OffsetDateTime::now_utc();

    // Same timestamp for every row, ids inserted out of order: only the
    // (created_at, id) order is the chain order.
    let ids = [
        Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap(),
        Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap(),
        Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap(),
    ];
    // Chain order is id-ascending: 1, 2, 3 (ids[1], ids[2], ids[0]).
    // Hashes are computed in that order, but rows are inserted in the
    // reverse physical order so a tie-blind ordering cannot pass by luck.
    let chain_order = [&ids[1], &ids[2], &ids[0]];
    let mut computed: Vec<(Uuid, NewAuditLog)> = Vec::new();
    let mut prev_hash: Option<String> = None;
    for (index, id) in chain_order.iter().enumerate() {
        let mut item = sample_item(&format!("tie-{index}"));
        let (assigned_prev, hash) = compute_audit_log_hash(&item, prev_hash.as_deref());
        item.prev_hash = assigned_prev;
        item.hash = hash;
        prev_hash = Some(item.hash.clone());
        computed.push((**id, item));
    }
    for (id, item) in computed.iter().rev() {
        insert_chained_row(&mut conn, *id, created_at, item);
    }

    let repo = AuditLogsRepository::new(test_pool());
    let verified = verify_audit_log_chain_batched(&repo, None)
        .await
        .expect("the tie-ordered chain verifies");
    assert_eq!(verified, 3);

    diesel::delete(audit_logs::table.filter(audit_logs::id.eq_any(ids.to_vec())))
        .execute(&mut conn)
        .expect("crafted rows cleanup");
}

#[actix_web::test]
async fn backfill_binary_chains_legacy_rows_with_empty_hashes() {
    clear_audit_logs();
    let mut conn = PgConnection::establish(&database_url()).expect("sync test connection");
    let base = OffsetDateTime::now_utc() - Duration::days(2);

    let mut legacy_ids = Vec::new();
    for index in 0..3 {
        let item = sample_item(&format!("legacy-{index}"));
        let id = Uuid::new_v4();
        // Legacy shape from before the chain migration: hash is the
        // empty-string default and prev_hash is NULL.
        insert_chained_row(&mut conn, id, base + Duration::seconds(index), &item);
        legacy_ids.push(id);
    }

    let output = Command::new(env!("CARGO_BIN_EXE_backfill_audit_log_hashes"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("DATABASE_URL", database_url())
        .output()
        .expect("backfill binary spawns");
    assert!(
        output.status.success(),
        "backfill succeeds: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let repo = AuditLogsRepository::new(test_pool());
    let verified = verify_audit_log_chain_batched(&repo, None)
        .await
        .expect("the backfilled chain verifies");
    assert!(verified >= 3, "legacy rows now verify with the chain");

    diesel::delete(audit_logs::table.filter(audit_logs::id.eq_any(legacy_ids)))
        .execute(&mut conn)
        .expect("legacy rows cleanup");
}

#[actix_web::test]
async fn anchor_chain_verifies_tamper_fails_and_backfill_fills() {
    clear_audit_logs();
    let mut conn = PgConnection::establish(&database_url()).expect("sync test connection");
    let secret = "test-anchor-secret";
    let repo = AuditLogsRepository::new(test_pool()).with_anchor_secret(secret.to_string());

    let mut ids = Vec::new();
    let mut anchors = Vec::new();
    for index in 0..3 {
        let created = repo
            .create(&sample_item(&format!("anchor-{index}")))
            .await
            .expect("anchored create succeeds");
        assert!(
            created.anchor_hmac.is_some(),
            "a secret-configured repository anchors every row"
        );
        ids.push(created.id);
        anchors.push(created.anchor_hmac.clone().expect("anchor stored"));
    }

    let verified = verify_audit_log_chain_batched(&repo, Some(secret))
        .await
        .expect("the anchored chain verifies");
    assert_eq!(verified, 3);

    let wrong_secret = verify_audit_log_chain_batched(&repo, Some("wrong-secret")).await;
    assert!(
        wrong_secret.is_err(),
        "verification under a different secret must fail"
    );

    // A forged anchor value is caught even though the plain hash chain
    // still verifies.
    diesel::update(audit_logs::table.find(ids[1]))
        .set(audit_logs::anchor_hmac.eq(Some("0".repeat(64))))
        .execute(&mut conn)
        .expect("anchor tamper setup failed");
    let tampered = verify_audit_log_chain_batched(&repo, Some(secret)).await;
    assert!(
        tampered.as_ref().map(|count| *count == 0).unwrap_or(false) || tampered.is_err(),
        "a tampered anchor must not verify"
    );
    let tamper_error = tampered.expect_err("tampered anchor is refused");
    assert!(
        tamper_error.to_lowercase().contains("anchor"),
        "the refusal names the anchor: {tamper_error}"
    );
    diesel::update(audit_logs::table.find(ids[1]))
        .set(audit_logs::anchor_hmac.eq(Some(anchors[1].clone())))
        .execute(&mut conn)
        .expect("anchor restore failed");

    // A row written without a secret carries no anchor; verification
    // under a secret refuses it until the backfill fills it.
    let plain_repo = AuditLogsRepository::new(test_pool());
    let unanchored = plain_repo
        .create(&sample_item("unanchored"))
        .await
        .expect("unanchored create succeeds");
    assert!(unanchored.anchor_hmac.is_none());
    assert!(
        verify_audit_log_chain_batched(&repo, Some(secret))
            .await
            .is_err(),
        "an unanchored row fails anchored verification"
    );

    let output = Command::new(env!("CARGO_BIN_EXE_backfill_audit_log_hashes"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("DATABASE_URL", database_url())
        .env("JWT_SECRETS", format!("testkid:{secret}"))
        .output()
        .expect("backfill binary spawns");
    assert!(
        output.status.success(),
        "backfill succeeds: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let verified = verify_audit_log_chain_batched(&repo, Some(secret))
        .await
        .expect("the backfilled anchored chain verifies");
    assert_eq!(verified, 4);

    // The export prints the head anchor one line at a time for external
    // anchoring: truncation past the exported head is detectable.
    let filled = repo
        .find(&unanchored.id)
        .await
        .expect("backfilled row read")
        .anchor_hmac
        .expect("backfill filled the anchor");
    let output = Command::new(env!("CARGO_BIN_EXE_audit_anchor_export"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("DATABASE_URL", database_url())
        .output()
        .expect("anchor export binary spawns");
    assert!(
        output.status.success(),
        "anchor export succeeds: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let exported = String::from_utf8_lossy(&output.stdout);
    assert!(
        exported.contains("audit-anchor-v1") && exported.contains(&filled),
        "the export names the head anchor: {exported}"
    );

    let mut all_ids = ids;
    all_ids.push(unanchored.id);
    diesel::delete(audit_logs::table.filter(audit_logs::id.eq_any(all_ids)))
        .execute(&mut conn)
        .expect("anchored rows cleanup");
}
