//! Audit anchor export: print the chain head as one canonical line.
//!
//! Run it on a schedule (cron, systemd timer, CI job) and keep the output
//! in append-only storage outside the database. The exported head anchor
//! pins how far the chain had honestly progressed at export time: a
//! later truncation or rewrite past that point disagrees with the
//! exported line even if the database-internal chain still verifies.
//!
//! Usage: cargo run --bin audit_anchor_export

use diesel::prelude::*;

use backend::db::schema::audit_logs;

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    dotenvy::dotenv().ok();

    let database_url = std::env::var("DATABASE_URL")?;
    let mut conn = PgConnection::establish(&database_url)?;

    let count: i64 = audit_logs::table.count().get_result(&mut conn)?;
    let tail: Option<(uuid::Uuid, time::OffsetDateTime, String, Option<String>)> =
        audit_logs::table
            .order_by((audit_logs::created_at.desc(), audit_logs::id.desc()))
            .select((
                audit_logs::id,
                audit_logs::created_at,
                audit_logs::hash,
                audit_logs::anchor_hmac,
            ))
            .first(&mut conn)
            .optional()?;

    let (tail_id, tail_created_at, tail_hash, tail_anchor) = match &tail {
        Some((id, created_at, hash, anchor)) => (
            id.to_string(),
            created_at
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default(),
            hash.clone(),
            anchor.clone().unwrap_or_default(),
        ),
        None => (String::new(), String::new(), String::new(), String::new()),
    };

    println!(
        "audit-anchor-v1 count={count} tail_id={tail_id} tail_created_at={tail_created_at} tail_hash={tail_hash} tail_anchor_hmac={tail_anchor}"
    );
    Ok(())
}
