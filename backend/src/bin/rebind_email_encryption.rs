//! One-shot upgrade of stored email ciphertexts to the AAD-bound format.
//!
//! Rows written before the binding existed carry the unbound cipher; they
//! still decrypt through the legacy fallback, but a value copied into
//! another field would open there too. This binary re-encrypts every
//! stored address under its purpose context (and the current key
//! version), with a compare-and-swap update per row so a concurrent
//! email change is skipped instead of overwritten.
//!
//! Operated manually like `rekey_otp_secrets`:
//! `DATABASE_URL=... cargo run --bin rebind_email_encryption`

use diesel::prelude::*;
use time::OffsetDateTime;
use uuid::Uuid;

use backend::db::schema::users;
use backend::security::SecurityService;

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    dotenvy::dotenv().ok();

    let database_url = std::env::var("DATABASE_URL")?;
    let security = SecurityService::from_env()?;
    let mut conn = PgConnection::establish(&database_url)?;

    let rows: Vec<(Uuid, Vec<u8>, i32)> = users::table
        .select((
            users::id,
            users::email_encrypted,
            users::encryption_key_version,
        ))
        .load(&mut conn)?;

    let mut rebound = 0_u64;
    let mut already_current = 0_u64;
    let mut skipped_concurrent_changes = 0_u64;

    for (user_id, encrypted, key_version) in rows {
        let plaintext = security
            .decrypt_email_fields(&encrypted, key_version)
            .map_err(|error| format!("failed to decrypt user {user_id}: {error}"))?;
        let protected = security
            .protect_email(&plaintext)
            .map_err(|error| format!("failed to rebind user {user_id}: {error}"))?;

        if protected.encrypted == encrypted && protected.key_version == key_version {
            already_current += 1;
            continue;
        }

        let original = encrypted.clone();
        let updated = diesel::update(
            users::table
                .find(user_id)
                .filter(users::email_encrypted.eq(original)),
        )
        .set((
            users::email_encrypted.eq(protected.encrypted),
            users::encryption_key_version.eq(protected.key_version),
            users::updated_at.eq(OffsetDateTime::now_utc()),
        ))
        .execute(&mut conn)?;

        if updated == 0 {
            skipped_concurrent_changes += 1;
        } else {
            rebound += 1;
        }
    }

    println!(
        "rebound={rebound} already_current={already_current} skipped_concurrent_changes={skipped_concurrent_changes}"
    );
    Ok(())
}
