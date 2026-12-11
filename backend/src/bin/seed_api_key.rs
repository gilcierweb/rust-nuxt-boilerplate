//! Mint or revoke a database-backed API key.
//!
//! Database keys authenticate by SHA-256 digest, carry a scope
//! (`full|proxy|metrics|docs`) and an optional expiry, and can be revoked
//! here with immediate effect — no restart and no `.env` edit. The
//! plaintext key is printed exactly once at creation; only its digest is
//! stored.
//!
//! Usage:
//!   seed_api_key create --label frontend-prod --scope proxy [--expires-days 90]
//!   seed_api_key revoke --label frontend-prod

use diesel::prelude::*;
use rand::RngCore;
use time::{Duration, OffsetDateTime};

use backend::db::schema::api_keys;
use backend::models::api_key::{ApiKey, ApiKeyScope, NewApiKey, api_key_digest};

type SeedResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn usage() -> ! {
    eprintln!(
        "usage:\n  seed_api_key create --label <name> --scope <full|proxy|metrics|docs> [--expires-days <n>]\n  seed_api_key revoke --label <name>"
    );
    std::process::exit(2)
}

/// Value of `--flag` in the argument list, or usage-exit when absent.
fn flag_value(args: &[String], flag: &str, required: bool) -> Option<String> {
    let position = args.iter().position(|arg| arg == flag)?;
    let value = args.get(position + 1)?;
    if value.starts_with("--") {
        if required {
            usage();
        }
        return None;
    }
    Some(value.clone())
}

fn generate_plaintext() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn create(conn: &mut PgConnection, args: &[String]) -> SeedResult<()> {
    let label = flag_value(args, "--label", true).unwrap_or_else(|| usage());
    let scope_value = flag_value(args, "--scope", true).unwrap_or_else(|| usage());
    let scope = ApiKeyScope::parse(&scope_value).unwrap_or_else(|| usage());
    let expires_at = match flag_value(args, "--expires-days", false) {
        Some(raw) => {
            let days: i64 = raw.parse().unwrap_or_else(|_| usage());
            if days <= 0 {
                usage();
            }
            Some(OffsetDateTime::now_utc() + Duration::days(days))
        },
        None => None,
    };

    let plaintext = generate_plaintext();
    let created: ApiKey = diesel::insert_into(api_keys::table)
        .values(&NewApiKey {
            label: label.clone(),
            key_digest: api_key_digest(&plaintext),
            scope,
            expires_at,
        })
        .returning(ApiKey::as_returning())
        .get_result(conn)?;

    println!("created api key label={label} scope={scope}");
    println!("id={}", created.id);
    println!("api_key={plaintext}");
    println!("store this key now: it is printed only once, only its digest is kept");
    Ok(())
}

fn revoke(conn: &mut PgConnection, args: &[String]) -> SeedResult<()> {
    let label = flag_value(args, "--label", true).unwrap_or_else(|| usage());
    let now = OffsetDateTime::now_utc();
    let affected = diesel::update(
        api_keys::table
            .filter(api_keys::label.eq(&label))
            .filter(api_keys::revoked_at.is_null()),
    )
    .set((
        api_keys::revoked_at.eq(Some(now)),
        api_keys::updated_at.eq(now),
    ))
    .execute(conn)?;
    println!("revoked {affected} api key(s) with label={label}");
    Ok(())
}

fn main() -> SeedResult<()> {
    dotenvy::dotenv().ok();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str).unwrap_or_else(|| usage());
    if !matches!(command, "create" | "revoke") {
        usage();
    }

    let database_url = std::env::var("DATABASE_URL")?;
    let mut conn = PgConnection::establish(&database_url)?;

    match command {
        "create" => create(&mut conn, &args[1..]),
        _ => revoke(&mut conn, &args[1..]),
    }
}
