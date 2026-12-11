//! Audit log hash-chain backfill binary.
//!
//! Rows written before the hash-chain migration carry `hash = ''` and
//! break verification at the first legacy entry. This one-off maintenance
//! job walks the chain in (created_at, id) order, recomputes each legacy
//! row's hash with the same canonicalization the repository uses, and
//! writes the linkage back. Already-chained rows are left untouched and
//! only anchor the running previous hash.
//!
//! Usage: cargo run --bin backfill_audit_log_hashes

use diesel::prelude::*;

use backend::db::schema::audit_logs;
use backend::models::audit_log::{AuditLog, NewAuditLog};
use backend::services::audit_log_service::compute_audit_log_hash;

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    dotenvy::dotenv().ok();

    let database_url = std::env::var("DATABASE_URL")?;
    let mut conn = PgConnection::establish(&database_url)?;

    let rows: Vec<AuditLog> = audit_logs::table
        .order_by((audit_logs::created_at.asc(), audit_logs::id.asc()))
        .load(&mut conn)?;

    let mut prev_hash: Option<String> = None;
    let mut backfilled = 0_u64;
    let mut skipped_concurrent_changes = 0_u64;

    for row in &rows {
        if !row.hash.is_empty() && row.prev_hash == prev_hash {
            prev_hash = Some(row.hash.clone());
            continue;
        }

        let item = NewAuditLog {
            actor_user_id: row.actor_user_id,
            actor_role_snapshot: row.actor_role_snapshot.clone(),
            action: row.action.clone(),
            resource_type: row.resource_type.clone(),
            resource_id: row.resource_id,
            ip_address: row.ip_address,
            user_agent: row.user_agent.clone(),
            request_id: row.request_id,
            changes: row.changes.clone(),
            metadata: row.metadata.clone(),
            prev_hash: None,
            hash: String::new(),
        };
        let (assigned_prev, hash) = compute_audit_log_hash(&item, prev_hash.as_deref());

        // Conditional on the observed hash: a concurrent writer that
        // already chained this row wins, and this run skips it.
        let updated = diesel::update(
            audit_logs::table
                .find(row.id)
                .filter(audit_logs::hash.eq(&row.hash)),
        )
        .set((
            audit_logs::prev_hash.eq(assigned_prev),
            audit_logs::hash.eq(&hash),
        ))
        .execute(&mut conn)?;

        if updated == 0 {
            skipped_concurrent_changes += 1;
        } else {
            backfilled += 1;
            prev_hash = Some(hash);
        }
    }

    println!("backfilled={backfilled} skipped_concurrent_changes={skipped_concurrent_changes}");
    Ok(())
}
