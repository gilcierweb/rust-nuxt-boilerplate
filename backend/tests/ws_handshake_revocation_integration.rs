//! Integration tests for the WebSocket handshake revocation rule.
//!
//! A signature-valid socket token must still be refused when the
//! credential version it carries predates the user's current version,
//! exactly like the HTTP path decides. A token carrying the current
//! version passes the revocation gate (the test harness cannot complete
//! the upgrade itself, so "passes" means the refusal is not a 401).
//!
//! Prerequisites:
//! - Redis running at REDIS_URL_TEST (default: redis://127.0.0.1:6379)

use std::sync::Arc;

use actix_web::http::StatusCode;
use actix_web::{App, test, web};
use deadpool::managed::Pool;
use deadpool_redis::{Config as RedisConfig, Runtime};
use diesel_async::AsyncPgConnection;
use diesel_async::pooled_connection::AsyncDieselConnectionManager;

use backend::AppState;
use backend::middleware::auth::{
    WEBSOCKET_TOKEN_USE, create_token_with_kid_and_credential_version,
};
use backend::repositories::access_token_blacklist::AccessTokenBlacklist;

fn redis_pool() -> deadpool_redis::Pool {
    let redis_url =
        std::env::var("REDIS_URL_TEST").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
    let mut cfg = RedisConfig::from_url(&redis_url);
    cfg.pool = Some(deadpool_redis::PoolConfig::new(5));
    cfg.create_pool(Some(Runtime::Tokio1))
        .expect("Failed to create Redis pool")
}

fn app_config() -> backend::config::AppConfig {
    let vars = [
        (
            "JWT_SECRET",
            "test-jwt-secret-key-for-ws-handshake-tests-32!",
        ),
        (
            "CSRF_SECRET_KEY",
            "test-csrf-secret-key-for-ws-handshake-tests-32!",
        ),
        ("DATABASE_URL", "postgres://localhost/test"),
        ("MASTER_KEY", "test-master-key-for-ws-handshake-tests-32b!!"),
        (
            "BLIND_INDEX_KEY",
            "test-blind-index-key-for-ws-handshake-tests-32!",
        ),
        (
            "REFRESH_TOKEN_HASH_SALT",
            "test-refresh-salt-for-ws-handshake-tests-32b!",
        ),
    ];

    backend::config::AppConfig::from_lookup(|key| {
        vars.iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| (*value).to_string())
    })
    .expect("failed to build test config")
}

fn database_url() -> String {
    std::env::var("DATABASE_URL_TEST")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/test_db".to_string())
}

/// App state for the handshake handler. The default pool points at a port
/// where nothing listens: the account-state lookup then fails closed and
/// the revocation tests stay independent of any database. The locked
/// account test passes the real test database URL instead.
fn app_state(config: &backend::config::AppConfig) -> web::Data<AppState> {
    app_state_with_db(config, "postgres://localhost:5999/dummy")
}

fn app_state_with_db(config: &backend::config::AppConfig, db_url: &str) -> web::Data<AppState> {
    let redis = redis_pool();

    let manager = AsyncDieselConnectionManager::<AsyncPgConnection>::new(db_url);
    let db = Pool::builder(manager)
        .max_size(1)
        .build()
        .expect("Failed to create dummy DB pool");

    web::Data::new(AppState {
        db,
        redis,
        config: Arc::new(config.clone()),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(redis_pool(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    })
}

fn ws_token(
    config: &backend::config::AppConfig,
    user_id: uuid::Uuid,
    credential_version: u64,
) -> String {
    create_token_with_kid_and_credential_version(
        user_id,
        uuid::Uuid::new_v4(),
        1,
        &config.jwt_secret,
        3600,
        WEBSOCKET_TOKEN_USE,
        None,
        &config.jwt_audience,
        Some(credential_version),
    )
    .expect("failed to mint the socket token")
}

macro_rules! handshake_status {
    ($app:expr, $token:expr) => {{
        let req = test::TestRequest::get()
            .uri("/ws")
            .insert_header((
                "sec-websocket-protocol",
                format!("boilerplate-ws, auth.{}", $token),
            ))
            .to_request();
        match test::try_call_service(&$app, req).await {
            Ok(resp) => resp.status(),
            Err(error) => error.as_response_error().status_code(),
        }
    }};
}

#[actix_web::test]
async fn handshake_refuses_a_token_from_before_the_credential_bump() {
    let config = app_config();
    let blacklist = AccessTokenBlacklist::new(redis_pool());
    let app = test::init_service(
        App::new()
            .app_data(app_state(&config))
            .app_data(web::Data::new(backend::ws::WsRedisState::new(
                redis_pool(),
                backend::ws::WsLimits::default(),
            )))
            .service(
                web::resource("/ws").route(web::get().to(backend::ws::redis_handler::ws_handler)),
            ),
    )
    .await;

    let user_id = uuid::Uuid::new_v4();
    blacklist
        .set_credential_epoch(&user_id, 60)
        .await
        .expect("credential bump");

    // A token carrying the current version passes the revocation gate.
    let fresh = ws_token(&config, user_id, 1);
    assert_ne!(
        handshake_status!(app, fresh),
        StatusCode::UNAUTHORIZED,
        "a current-version token must not be refused as revoked"
    );

    // A token minted before the bump (same second, so the legacy epoch
    // comparison alone would let it through) is refused.
    let stale = ws_token(&config, user_id, 0);
    assert_eq!(handshake_status!(app, stale), StatusCode::UNAUTHORIZED);
}

#[actix_web::test]
async fn handshake_refuses_a_token_of_a_locked_account() {
    use diesel::Connection;
    use diesel::prelude::*;

    let config = app_config();
    let blacklist = AccessTokenBlacklist::new(redis_pool());
    let app = test::init_service(
        App::new()
            .app_data(app_state_with_db(&config, &database_url()))
            .app_data(web::Data::new(backend::ws::WsRedisState::new(
                redis_pool(),
                backend::ws::WsLimits::default(),
            )))
            .service(
                web::resource("/ws").route(web::get().to(backend::ws::redis_handler::ws_handler)),
            ),
    )
    .await;

    // A confirmed, locked account row (the minimal insert the other
    // suites use: protected email columns only). The shared test config
    // carries valid base64 key material for the email protection.
    let shared_config = backend::config::test_config::test_config();
    let security =
        backend::security::SecurityService::from_config(&shared_config).expect("security service");
    let email = format!("locked-ws-{}@example.com", uuid::Uuid::new_v4());
    let protected = security.protect_email(&email).expect("email protection");

    let mut conn = diesel::PgConnection::establish(&database_url()).expect("sync test connection");
    let now = time::OffsetDateTime::now_utc();
    let user_id: uuid::Uuid = diesel::insert_into(backend::db::schema::users::table)
        .values((
            backend::db::schema::users::email_blind_index.eq(&protected.blind_index),
            backend::db::schema::users::email_encrypted.eq(&protected.encrypted),
            backend::db::schema::users::encryption_key_version.eq(protected.key_version),
            backend::db::schema::users::encrypted_password.eq("locked-ws-test-hash"),
            backend::db::schema::users::confirmed_at.eq(Some(now)),
            backend::db::schema::users::locked_at.eq(Some(now)),
        ))
        .returning(backend::db::schema::users::id)
        .get_result(&mut conn)
        .expect("locked user insert");

    blacklist
        .set_credential_epoch(&user_id, 60)
        .await
        .expect("credential bump");

    let token = ws_token(&config, user_id, 1);
    assert_eq!(
        handshake_status!(app, token),
        StatusCode::UNAUTHORIZED,
        "a locked account's current-version token must not open a socket"
    );

    diesel::delete(backend::db::schema::users::table.find(user_id))
        .execute(&mut conn)
        .expect("locked user cleanup");
}
