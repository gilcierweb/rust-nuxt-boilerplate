//! Integration tests for the RequireApiKey middleware against a real
//! Postgres + Redis: database-backed keys authenticate by digest, honour
//! their scope, expiry and revocation, and stamp their last use. The
//! env-configured bootstrap keys keep working as full-scope keys.
//!
//! Prerequisites:
//! - Postgres at DATABASE_URL_TEST (default:
//!   postgres://postgres:postgres@localhost:5432/test_db) with migrations
//!   applied (including create_api_keys)
//! - Redis at REDIS_URL_TEST (default: redis://127.0.0.1:6379)

use std::sync::Arc;

use actix_web::{App, HttpResponse, test, web};
use deadpool::managed::Pool;
use deadpool_redis::{Config as RedisConfig, Runtime};
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use diesel_async::pooled_connection::AsyncDieselConnectionManager;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use backend::config::test_config::test_config;
use backend::db::schema::api_keys;
use backend::middleware::api_key_middleware::RequireApiKey;
use backend::models::api_key::{ApiKeyScope, NewApiKey, api_key_digest};
use backend::repositories::api_keys_repository::ApiKeysRepository;
use backend::repositories::container::AppContainer;
use backend::repositories::traits::api_keys_trait::IApiKeyRepository;

fn database_url() -> String {
    std::env::var("DATABASE_URL_TEST")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/test_db".to_string())
}

fn db_pool() -> Pool<AsyncDieselConnectionManager<diesel_async::AsyncPgConnection>> {
    let manager =
        AsyncDieselConnectionManager::<diesel_async::AsyncPgConnection>::new(database_url());
    Pool::builder(manager)
        .max_size(4)
        .build()
        .expect("Failed to create DB pool")
}

fn redis_pool() -> deadpool_redis::Pool {
    let redis_url =
        std::env::var("REDIS_URL_TEST").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
    let mut cfg = RedisConfig::from_url(&redis_url);
    cfg.pool = Some(deadpool_redis::PoolConfig::new(5));
    cfg.create_pool(Some(Runtime::Tokio1))
        .expect("Failed to create Redis pool")
}

async fn ok_handler() -> HttpResponse {
    HttpResponse::Ok().finish()
}

/// A real container (real DB + Redis) so the middleware resolves
/// database-backed keys, with one env bootstrap key in the config.
fn container() -> web::Data<AppContainer> {
    let mut config = test_config();
    config.backend_api_keys = vec!["env-bootstrap-key".to_string()];
    web::Data::new(AppContainer::new(db_pool(), redis_pool(), config))
}

async fn insert_key(
    repo: &ApiKeysRepository,
    scope: ApiKeyScope,
    expires_at: Option<OffsetDateTime>,
) -> (String, Uuid) {
    let plaintext = format!("db-key-{}", Uuid::new_v4());
    let created = repo
        .create(&NewApiKey {
            label: format!("test-{}", Uuid::new_v4()),
            key_digest: api_key_digest(&plaintext),
            scope,
            expires_at,
        })
        .await
        .expect("key create failed");
    (plaintext, created.id)
}

async fn delete_key(
    pool: &Pool<AsyncDieselConnectionManager<diesel_async::AsyncPgConnection>>,
    id: Uuid,
) {
    let mut conn = pool.get().await.expect("Failed to get connection");
    diesel::delete(api_keys::table.find(id))
        .execute(&mut *conn)
        .await
        .expect("key cleanup failed");
}

#[actix_web::test]
async fn database_keys_honour_scope_expiry_and_revocation() {
    let container = container();
    let repo = ApiKeysRepository::new(db_pool());
    let cleanup_pool = db_pool();

    let app = test::init_service(
        App::new().app_data(container.clone()).service(
            web::scope("/api/v1")
                .wrap(RequireApiKey::default())
                .route("/data", web::get().to(ok_handler))
                .route("/metrics", web::get().to(ok_handler)),
        ),
    )
    .await;

    // A proxy-scoped key works on the general surface...
    let (proxy_key, proxy_id) = insert_key(&repo, ApiKeyScope::Proxy, None).await;
    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/data")
            .insert_header(("X-API-Key", proxy_key.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(
        resp.status(),
        200,
        "a proxy-scoped key passes the general API"
    );

    // ...but not on the API-key-only metrics surface.
    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/metrics")
            .insert_header(("X-API-Key", proxy_key.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(
        resp.status(),
        401,
        "a proxy-scoped key must not reach metrics"
    );

    // A metrics-scoped key reaches metrics.
    let (metrics_key, metrics_id) = insert_key(&repo, ApiKeyScope::Metrics, None).await;
    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/metrics")
            .insert_header(("X-API-Key", metrics_key.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200, "a metrics-scoped key passes metrics");

    // The env bootstrap key remains a full-scope credential.
    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/metrics")
            .insert_header(("X-API-Key", "env-bootstrap-key"))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200, "the env bootstrap key keeps full scope");

    // An expired key is refused even on its own surface.
    let (expired_key, expired_id) = insert_key(
        &repo,
        ApiKeyScope::Full,
        Some(OffsetDateTime::now_utc() - Duration::minutes(1)),
    )
    .await;
    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/data")
            .insert_header(("X-API-Key", expired_key.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 401, "an expired key is refused");

    delete_key(&cleanup_pool, proxy_id).await;
    delete_key(&cleanup_pool, metrics_id).await;
    delete_key(&cleanup_pool, expired_id).await;
}

#[actix_web::test]
async fn revoked_key_is_refused_and_use_is_stamped() {
    let container = container();
    let repo = ApiKeysRepository::new(db_pool());
    let cleanup_pool = db_pool();

    let app = test::init_service(
        App::new().app_data(container.clone()).service(
            web::scope("/api/v1")
                .wrap(RequireApiKey::default())
                .route("/data", web::get().to(ok_handler)),
        ),
    )
    .await;

    let (plaintext, id) = insert_key(&repo, ApiKeyScope::Full, None).await;

    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/data")
            .insert_header(("X-API-Key", plaintext.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);

    let used = Arc::new(repo)
        .find_valid_by_digest(&api_key_digest(&plaintext))
        .await
        .expect("digest lookup failed")
        .expect("the key resolves");
    assert!(
        used.last_used_at.is_some(),
        "a successful authentication stamps last_used_at"
    );

    let label_row: String = {
        let mut conn = cleanup_pool.get().await.expect("Failed to get connection");
        api_keys::table
            .select(api_keys::label)
            .find(id)
            .first(&mut *conn)
            .await
            .expect("label read failed")
    };
    let repo2 = ApiKeysRepository::new(db_pool());
    repo2
        .revoke_by_label(&label_row)
        .await
        .expect("revoke failed");

    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/data")
            .insert_header(("X-API-Key", plaintext.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(
        resp.status(),
        401,
        "a revoked key is refused without a restart"
    );

    delete_key(&cleanup_pool, id).await;
}
