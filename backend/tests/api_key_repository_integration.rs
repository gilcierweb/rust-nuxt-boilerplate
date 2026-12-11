//! Integration tests for the API key repository against a real Postgres.
//!
//! Prerequisites:
//! - Postgres at DATABASE_URL_TEST (default:
//!   postgres://postgres:postgres@localhost:5432/test_db) with migrations
//!   applied (including create_api_keys)
//!
//! Every key carries a unique label and is removed by id, so the suites
//! can run against a shared database.

use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use diesel_async::pooled_connection::AsyncDieselConnectionManager;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use backend::db::database::DBPool;
use backend::models::api_key::{ApiKeyScope, NewApiKey, api_key_digest};
use backend::repositories::api_keys_repository::ApiKeysRepository;
use backend::repositories::traits::api_keys_trait::IApiKeyRepository;

fn database_url() -> String {
    std::env::var("DATABASE_URL_TEST")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/test_db".to_string())
}

fn pool() -> DBPool {
    let manager =
        AsyncDieselConnectionManager::<diesel_async::AsyncPgConnection>::new(database_url());
    deadpool::managed::Pool::builder(manager)
        .max_size(2)
        .build()
        .expect("Failed to create pool")
}

async fn cleanup(pool: &DBPool, id: Uuid) {
    let mut conn = pool.get().await.expect("Failed to get connection");
    diesel::delete(backend::db::schema::api_keys::table.find(id))
        .execute(&mut *conn)
        .await
        .expect("Failed to clean the test key");
}

fn sample_key(scope: ApiKeyScope, expires_at: Option<OffsetDateTime>) -> (String, NewApiKey) {
    let plaintext = format!("test-key-{}", Uuid::new_v4());
    let item = NewApiKey {
        label: format!("test-{}", Uuid::new_v4()),
        key_digest: api_key_digest(&plaintext),
        scope,
        expires_at,
    };
    (plaintext, item)
}

#[actix_web::test]
async fn created_key_round_trips_by_digest_with_its_scope() {
    let pool = pool();
    let repo = ApiKeysRepository::new(pool.clone());
    let (plaintext, item) = sample_key(
        ApiKeyScope::Proxy,
        Some(OffsetDateTime::now_utc() + Duration::days(30)),
    );

    let created = repo.create(&item).await.expect("key create failed");
    assert_eq!(created.scope, ApiKeyScope::Proxy);
    assert!(created.last_used_at.is_none());

    let found = repo
        .find_valid_by_digest(&api_key_digest(&plaintext))
        .await
        .expect("digest lookup failed")
        .expect("a valid key resolves by digest");
    assert_eq!(found.id, created.id);

    let missing = repo
        .find_valid_by_digest(&api_key_digest("not-the-key"))
        .await
        .expect("digest lookup failed");
    assert!(missing.is_none(), "an unknown digest resolves to nothing");

    cleanup(&pool, created.id).await;
}

#[actix_web::test]
async fn expired_and_revoked_keys_do_not_resolve() {
    let pool = pool();
    let repo = ApiKeysRepository::new(pool.clone());

    let (expired_plain, expired_item) = sample_key(
        ApiKeyScope::Full,
        Some(OffsetDateTime::now_utc() - Duration::minutes(1)),
    );
    let expired = repo.create(&expired_item).await.expect("key create failed");
    let expired_lookup = repo
        .find_valid_by_digest(&api_key_digest(&expired_plain))
        .await
        .expect("digest lookup failed");
    assert!(expired_lookup.is_none(), "an expired key does not resolve");

    let (revoked_plain, revoked_item) = sample_key(ApiKeyScope::Metrics, None);
    let label = revoked_item.label.clone();
    let revoked = repo.create(&revoked_item).await.expect("key create failed");
    let affected = repo
        .revoke_by_label(&label)
        .await
        .expect("revoke by label failed");
    assert_eq!(affected, 1);
    let revoked_lookup = repo
        .find_valid_by_digest(&api_key_digest(&revoked_plain))
        .await
        .expect("digest lookup failed");
    assert!(revoked_lookup.is_none(), "a revoked key does not resolve");

    cleanup(&pool, expired.id).await;
    cleanup(&pool, revoked.id).await;
}

#[actix_web::test]
async fn seed_binary_creates_and_revokes_keys() {
    let pool = pool();
    let repo = ApiKeysRepository::new(pool.clone());
    let label = format!("test-bin-{}", Uuid::new_v4());

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_seed_api_key"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("DATABASE_URL", database_url())
        .args(["create", "--label", &label, "--scope", "proxy"])
        .output()
        .expect("seed_api_key create spawns");
    assert!(
        output.status.success(),
        "create succeeds: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let plaintext = stdout
        .lines()
        .find_map(|line| line.strip_prefix("api_key="))
        .expect("create prints the plaintext key once")
        .to_string();
    let id: Uuid = stdout
        .lines()
        .find_map(|line| line.strip_prefix("id="))
        .expect("create prints the key id")
        .parse()
        .expect("id parses");

    let created = repo
        .find_valid_by_digest(&api_key_digest(&plaintext))
        .await
        .expect("digest lookup failed")
        .expect("the minted key resolves");
    assert_eq!(created.scope, ApiKeyScope::Proxy);

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_seed_api_key"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("DATABASE_URL", database_url())
        .args(["revoke", "--label", &label])
        .output()
        .expect("seed_api_key revoke spawns");
    assert!(
        output.status.success(),
        "revoke succeeds: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let after = repo
        .find_valid_by_digest(&api_key_digest(&plaintext))
        .await
        .expect("digest lookup failed");
    assert!(after.is_none(), "the revoked key no longer resolves");

    cleanup(&pool, id).await;
}

#[actix_web::test]
async fn touch_last_used_stamps_the_row() {
    let pool = pool();
    let repo = ApiKeysRepository::new(pool.clone());
    let (plaintext, item) = sample_key(ApiKeyScope::Docs, None);
    let created = repo.create(&item).await.expect("key create failed");

    let affected = repo
        .touch_last_used(&created.id)
        .await
        .expect("touch failed");
    assert_eq!(affected, 1);

    let found = repo
        .find_valid_by_digest(&api_key_digest(&plaintext))
        .await
        .expect("digest lookup failed")
        .expect("the key still resolves");
    assert!(
        found.last_used_at.is_some(),
        "last_used_at is stamped after the touch"
    );

    cleanup(&pool, created.id).await;
}
