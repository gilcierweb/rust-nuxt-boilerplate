use diesel::prelude::*;
use time::OffsetDateTime;
use uuid::Uuid;

use backend::db::schema::users;
use backend::security::otp_encryption::OtpEncryption;

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    dotenvy::dotenv().ok();

    let database_url = std::env::var("DATABASE_URL")?;
    let encryption = OtpEncryption::from_env()?;
    let current_version = i32::try_from(encryption.current_version())?;
    let mut conn = PgConnection::establish(&database_url)?;

    let rows: Vec<(Uuid, Option<String>, i32)> = users::table
        .filter(users::otp_secret.is_not_null())
        .select((users::id, users::otp_secret, users::otp_key_version))
        .load(&mut conn)?;

    let mut rekeyed = 0_u64;
    let mut skipped_concurrent_changes = 0_u64;

    for (user_id, stored_secret, key_version) in rows {
        let Some(original) = stored_secret else {
            continue;
        };

        let encrypted = encryption
            .reencrypt(&user_id, &original, key_version)
            .map_err(|error| format!("failed to rekey user {user_id}: {error}"))?;
        let original_secret = original.clone();

        let updated = diesel::update(
            users::table
                .find(user_id)
                .filter(users::otp_secret.eq(original_secret)),
        )
        .set((
            users::otp_secret.eq(encrypted),
            users::otp_key_version.eq(current_version),
            users::updated_at.eq(OffsetDateTime::now_utc()),
        ))
        .execute(&mut conn)?;

        if updated == 0 {
            skipped_concurrent_changes += 1;
        } else {
            rekeyed += 1;
        }
    }

    println!("rekeyed={rekeyed} skipped_concurrent_changes={skipped_concurrent_changes}");
    Ok(())
}
