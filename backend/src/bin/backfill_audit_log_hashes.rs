//! Audit log hash-chain backfill binary.
//!
//! Rows written before the hash-chain migration carry `hash = ''` and
//! break verification at the first legacy entry. This one-off maintenance
//! job walks the chain in (created_at, id) order, recomputes each legacy
//! row's hash with the same canonicalization the repository uses, and
//! writes the linkage back. Already-chained rows are left untouched and
//! only anchor the running previous hash.
//!
//! With `JWT_SECRETS` in the environment (first entry's secret, the same
//! key the application derives its audit anchor from), the walk also
//! fills `anchor_hmac` on every row that lacks one, in chain order, so
//! anchored verification passes over the whole history. Without it the
//! binary keeps the hash-only behaviour.
//!
//! Usage: cargo run --bin backfill_audit_log_hashes

use diesel::prelude::*;

use backend::db::schema::audit_logs;
use backend::models::audit_log::{AuditLog, NewAuditLog};
use backend::services::audit_log_service::{compute_anchor_hmac, compute_audit_log_hash};

fn anchor_secret_from_env() -> Option<String> {
    let raw = std::env::var("JWT_SECRETS").ok()?;
    let first_entry = raw.split(',').next()?;
    let secret = first_entry.split(':').nth(1)?.trim();
    (!secret.is_empty()).then(|| secret.to_string())
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    dotenvy::dotenv().ok();

    let database_url = std::env::var("DATABASE_URL")?;
    let mut conn = PgConnection::establish(&database_url)?;
    let anchor_secret = anchor_secret_from_env();

    let rows: Vec<AuditLog> = audit_logs::table
        .order_by((audit_logs::created_at.asc(), audit_logs::id.asc()))
        .load(&mut conn)?;

    let mut prev_hash: Option<String> = None;
    let mut prev_anchor: Option<String> = None;
    let mut backfilled = 0_u64;
    let mut anchors_filled = 0_u64;
    let mut skipped_concurrent_changes = 0_u64;

    for row in &rows {
        let final_hash = if !row.hash.is_empty() && row.prev_hash == prev_hash {
            row.hash.clone()
        } else {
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
                anchor_hmac: row.anchor_hmac.clone(),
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
            }
            hash
        };
        prev_hash = Some(final_hash.clone());

        if let Some(secret) = &anchor_secret {
            if let Some(existing) = &row.anchor_hmac {
                prev_anchor = Some(existing.clone());
                continue;
            }
            let anchor =
                compute_anchor_hmac(secret, prev_anchor.as_deref(), &final_hash, &row.created_at);
            let updated = diesel::update(
                audit_logs::table
                    .find(row.id)
                    .filter(audit_logs::anchor_hmac.is_null()),
            )
            .set(audit_logs::anchor_hmac.eq(&anchor))
            .execute(&mut conn)?;
            if updated == 0 {
                skipped_concurrent_changes += 1;
            } else {
                anchors_filled += 1;
            }
            prev_anchor = Some(anchor);
        }
    }

    println!(
        "backfilled={backfilled} anchors_filled={anchors_filled} skipped_concurrent_changes={skipped_concurrent_changes}"
    );
    Ok(())
}
