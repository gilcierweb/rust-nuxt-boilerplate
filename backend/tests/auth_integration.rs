//! Integration tests for the full auth flow.
//!
//! These tests spin up a real Actix-web app with Postgres + Redis and test
//! the complete register → login → access → refresh → logout cycle.
//!
//! Prerequisites:
//! - Postgres running at DATABASE_URL_TEST (default: postgres://postgres:postgres@localhost:5432/test_db)
//! - Redis running at REDIS_URL_TEST (default: redis://127.0.0.1:6379)
//! - Migrations applied: `diesel migration run --database-url $DATABASE_URL_TEST`

use std::sync::Arc;

use actix_web::dev::Service;
use actix_web::{App, test, web};
use deadpool::managed::Pool;
use deadpool_redis::{Config as RedisConfig, Runtime};
use diesel::Connection;
use diesel_async::pooled_connection::AsyncDieselConnectionManager;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde_json::Value;
use time::OffsetDateTime;
use uuid::Uuid as UuidType;

mod common;

use backend::db::schema::users;
use backend::services::rbac_catalog_service;
use common::dispatch;
use diesel::prelude::*;

/// Serializes the shared catalog seed across the parallel tests.
static CATALOG_SEED_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

struct TestDb {
    pool: Pool<AsyncDieselConnectionManager<AsyncPgConnection>>,
}

impl TestDb {
    async fn new() -> Self {
        let database_url = std::env::var("DATABASE_URL_TEST")
            .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/test_db".to_string());

        let manager = AsyncDieselConnectionManager::<AsyncPgConnection>::new(database_url);
        let pool = Pool::builder(manager)
            .max_size(4)
            .build()
            .expect("Failed to create pool");
        Self { pool }
    }

    fn pool(&self) -> &Pool<AsyncDieselConnectionManager<AsyncPgConnection>> {
        &self.pool
    }
}

fn redis_pool() -> deadpool_redis::Pool {
    let redis_url =
        std::env::var("REDIS_URL_TEST").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
    let mut cfg = RedisConfig::from_url(&redis_url);
    cfg.pool = Some(deadpool_redis::PoolConfig::new(5));
    cfg.create_pool(Some(Runtime::Tokio1))
        .expect("Failed to create Redis pool")
}

/// Seeds the canonical catalog (idempotent, serialized against other tests).
///
/// The registration assigns the default role by name, so the role must exist
/// before the flow runs: a missing role refuses the registration (fail
/// closed).
fn seed_catalog() {
    let _guard = CATALOG_SEED_MUTEX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let database_url = std::env::var("DATABASE_URL_TEST")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/test_db".to_string());
    let mut conn = diesel::PgConnection::establish(&database_url)
        .expect("Failed to connect for the catalog seed");
    rbac_catalog_service::ensure_canonical_catalog(&mut conn).expect("catalog seed run failed");
}

fn test_config() -> backend::config::AppConfig {
    use backend::config::app_config::Environment;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    let database_url = std::env::var("DATABASE_URL_TEST")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/test_db".to_string());
    let redis_url =
        std::env::var("REDIS_URL_TEST").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());

    // Generate a unique JWT secret per test run to avoid token collisions
    let jwt_secret = std::env::var("JWT_SECRET").unwrap_or_else(|_| {
        let mut rng = StdRng::from_entropy();
        const CHARSET: &[u8] =
            b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789!@#$%^&*";
        (0..64)
            .map(|_| CHARSET[rng.gen_range(0..CHARSET.len())] as char)
            .collect::<String>()
    });
    let csrf_key = jwt_secret.clone();
    // The encryption keys come from the shared helper: every integration suite
    // writes to the same test database, so a subject registered here must stay
    // readable by the handlers of the other suites (the admin user list
    // decrypts the whole page it returns). A local fallback made those rows
    // undecryptable and turned the list into a 500.
    let shared = backend::config::test_config::test_config();
    let (master_key, blind_index_key) = (shared.master_key, shared.blind_index_key);

    backend::config::AppConfig {
        host: "127.0.0.1".to_string(),
        port: 8080,
        https_port: 8443,
        tls_enabled: false,
        tls_cert_path: String::new(),
        tls_key_path: String::new(),
        frontend_url: "http://localhost:3000".to_string(),
        environment: Environment::Test,
        database_url,
        db_pool_size: 4,
        db_pool_min_idle: Some(1),
        db_pool_max_lifetime_secs: Some(1800),
        db_pool_idle_timeout_secs: Some(600),
        db_pool_connection_timeout_secs: 10,
        db_statement_timeout_secs: 30,
        redis_url,
        redis_pool_size: 5,
        jwt_secret: jwt_secret.clone(),
        jwt_public_key: None,
        jwt_audience: backend::middleware::auth::DEFAULT_TOKEN_AUDIENCE.to_string(),
        jwt_access_expiry_secs: 3600,
        jwt_refresh_expiry_secs: 3600,
        master_key,
        blind_index_key,
        current_encryption_key_version: 1,
        backend_api_keys: vec![],
        resend_api_key: String::new(),
        email_from: "test@example.com".to_string(),
        email_from_name: "Test".to_string(),
        email_transport: backend::config::app_config::EmailTransportKind::Resend,
        smtp_url: String::new(),
        smtp_timeout_secs: 30,
        bunny_storage_zone: String::new(),
        bunny_storage_key: String::new(),
        bunny_cdn_url: String::new(),
        bunny_token_key: String::new(),
        bunny_stream_library_id: String::new(),
        bunny_stream_key: String::new(),
        bunny_stream_webhook_secret: String::new(),
        b2_key_id: String::new(),
        b2_application_key: String::new(),
        b2_bucket_id: String::new(),
        b2_bucket_name: String::new(),
        b2_endpoint: String::new(),
        stripe_secret_key: String::new(),
        stripe_webhook_secret: String::new(),
        stripe_publishable_key: String::new(),
        platform_commission_percent: 20.0,
        min_subscription_price_cents: 500,
        max_subscription_price_cents: 50_000,
        min_withdrawal_amount_cents: 2_000,
        totp_issuer: "Test".to_string(),
        totp_encryption_key: shared.totp_encryption_key.clone(),
        totp_encryption_key_version: shared.totp_encryption_key_version,
        totp_encryption_previous_keys: shared.totp_encryption_previous_keys.clone(),
        max_video_size_bytes: 1024 * 1024 * 10,
        max_photo_size_bytes: 1024 * 1024 * 5,
        max_audio_size_bytes: 1024 * 1024 * 5,
        json_payload_limit: 1024 * 1024,
        form_payload_limit: 2 * 1024 * 1024,
        csrf_secret_key: csrf_key,
        refresh_token_hash_salt: "test-salt-for-refresh-tokens-16b!".to_string(),
        account_lockout_duration_secs: 15 * 60,
        pix_webhook_secret: String::new(),
        rate_limit_enabled: false,
        captcha_provider: backend::security::captcha::CaptchaProvider::None,
        captcha_secret: None,
        captcha_verify_url: None,
        disposable_email_blocking: false,
        extra_disposable_domains: vec![],
        email_mx_check_enabled: false,
        email_dns_resolver_url: None,
        register_daily_limit: 2000,
        register_default_role: "customer".to_string(),
        alert_429_enabled: true,
        alert_429_threshold_share: 0.10,
        alert_429_window_secs: 30,
        argon2_m_cost: 65536,
        argon2_t_cost: 3,
        argon2_p_cost: 1,
        trusted_proxies: Vec::new(),
        jwt_secrets: vec![backend::config::app_config::JwtSecretKey {
            kid: "test-key-1".to_string(),
            secret: jwt_secret,
            created_at: OffsetDateTime::UNIX_EPOCH,
            expires_at: None,
        }],
        cookie_secure_override: false,
    }
}

fn extract_cookie(
    response: &actix_web::dev::ServiceResponse<impl actix_web::body::MessageBody>,
    name: &str,
) -> Option<String> {
    let name_prefix = format!("{}=", name);
    for value in response.headers().get_all("set-cookie") {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for line in value.lines() {
            if line.starts_with(&name_prefix) {
                let value = line.split(';').next()?;
                return Some(value.strip_prefix(&name_prefix)?.to_string());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Every integration suite writes its subjects to the same test database, so
/// the suites must encrypt with the same keys: a row written by one suite has
/// to be readable by the handlers of another (the admin list decrypts every
/// email of the page it returns). This test failed when this file carried its
/// own key fallback, which made `handler_authorization_integration` return
/// 500 `DB_ERROR` on the rows registered here.
#[actix_web::test]
async fn the_test_config_shares_the_encryption_keys_with_the_shared_helper() {
    let auth = test_config();
    let shared = backend::config::test_config::test_config();

    assert_eq!(
        auth.master_key, shared.master_key,
        "the master key must be the shared one"
    );
    assert_eq!(
        auth.blind_index_key, shared.blind_index_key,
        "the blind index key must be the shared one"
    );
}

#[actix_web::test]
async fn extract_cookie_checks_all_set_cookie_headers() {
    let response = actix_web::HttpResponse::Ok()
        .append_header(("set-cookie", "refresh_token=refresh; Path=/"))
        .append_header(("set-cookie", "csrf_token=csrf; Path=/"))
        .finish();
    let request = test::TestRequest::get().to_http_request();
    let response = actix_web::dev::ServiceResponse::new(request, response);

    assert_eq!(
        extract_cookie(&response, "csrf_token"),
        Some("csrf".to_string())
    );
}

#[actix_web::test]
async fn test_full_auth_cycle() {
    seed_catalog();
    let db = TestDb::new().await;
    // Use existing schema from diesel migrations (applied in CI before this test)
    // db.drop_all_tables().await;
    // db.create_auth_schema().await;

    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });

    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));

    let ws_state = web::Data::new(backend::ws::WsRedisState::new(
        r_pool.clone(),
        backend::ws::WsLimits::default(),
    ));

    let app = test::init_service(
        App::new()
            .app_data(state)
            .app_data(container)
            .app_data(ws_state)
            .app_data(web::JsonConfig::default().limit(1024 * 1024).error_handler(
                |_error, _request| {
                    backend::errors::AppError::BadRequest("bad request".to_string()).into()
                },
            ))
            .service(
                web::scope("/api/v1")
                    .service(
                        // Mirror the production /auth middleware chain (JwtAuth
                        // outermost, CsrfProtection innermost): the real
                        // Bearer + CSRF flows are exercised end-to-end.
                        web::scope("/auth")
                            .wrap(backend::middleware::csrf_protection::CsrfProtection::new(vec![]))
                            .wrap(backend::middleware::auth::JwtAuth::new(
                                backend::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                                    .with_token_blacklist(Arc::new(
                                        backend::repositories::access_token_blacklist::AccessTokenBlacklist::new(r_pool.clone()),
                                    )),
                            ))
                            .service(backend::controllers::auth_controller::register)
                            .service(backend::controllers::auth_controller::login)
                            .service(backend::controllers::auth_controller::session)
                            .service(backend::controllers::auth_controller::session_trailing)
                            .service(backend::controllers::auth_controller::refresh)
                            .service(backend::controllers::auth_controller::logout)
                            .service(backend::controllers::auth_controller::me)
                            .service(backend::controllers::auth_controller::recover_password)
                            .service(backend::controllers::auth_controller::reset_password)
                            .service(backend::controllers::auth_controller::confirm)
                            .service(backend::controllers::auth_controller::change_password)
                            .service(backend::controllers::auth_controller::setup_2fa)
                            .service(backend::controllers::auth_controller::enable_2fa)
                            .service(backend::controllers::auth_controller::disable_2fa),
                    )
                    .service(backend::controllers::health_controller::health_check),
            ),
    )
    .await;

    // --- Step 1: Register ---
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": "test@example.com",
                "password": "StrongPass123!@#",
                "password_confirmation": "StrongPass123!@#"
            }))
            .to_request(),
    )
    .await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    println!("Register: {} - {:?}", status, body);
    assert!(status.is_success() || status.as_u16() == 409);

    // --- Step 1b: Confirm email (required for login) ---
    if status.is_success() {
        let user_id = body["user_id"].as_str().unwrap();
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::update(users::table.find(UuidType::parse_str(user_id).unwrap()))
            .set(users::confirmed_at.eq(Some(OffsetDateTime::now_utc())))
            .execute(&mut *conn)
            .await
            .expect("Failed to confirm user email");
    }

    // --- Step 2: Login ---
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({
                "email": "test@example.com",
                "password": "StrongPass123!@#"
            }))
            .to_request(),
    )
    .await;
    let status = resp.status();
    let refresh_cookie = extract_cookie(&resp, "refresh_token");
    let body: Value = test::read_body_json(resp).await;
    println!("Login: {} - {:?}", status, body);
    assert!(status.is_success(), "Login failed: {:?}", body);

    let access_token = body["access_token"].as_str().unwrap();
    println!("Refresh cookie: {:?}", refresh_cookie);

    // --- Step 3: Access protected endpoint (real Bearer auth) ---
    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/auth/me")
            .insert_header(("Authorization", format!("Bearer {}", access_token)))
            .to_request(),
    )
    .await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    println!("Me: {} - {:?}", status, body);
    assert!(status.is_success(), "Me failed: {:?}", body);
    assert_eq!(body["email"], "test@example.com");

    // Missing Bearer → 401 (the middleware inserts Claims; the extractor
    // must reject when they are absent).
    let resp = dispatch!(app, || { test::TestRequest::get().uri("/api/v1/auth/me") });
    assert_eq!(resp.status(), 401, "me without Bearer must be rejected");

    // Garbage Bearer → 401.
    let resp = dispatch!(app, || {
        test::TestRequest::get()
            .uri("/api/v1/auth/me")
            .insert_header(("Authorization", "Bearer not-a-real-token"))
    });
    assert_eq!(
        resp.status(),
        401,
        "me with garbage Bearer must be rejected"
    );

    // --- Step 4: Refresh token (cookie-authenticated + CSRF) ---
    // The refresh cookie alone is not enough: refresh is a cookie-based
    // state change, so the CSRF middleware requires the csrf-token header.
    // Obtain the CSRF cookie first — the middleware sets it on GET
    // responses when not already present.
    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/auth/session")
            .insert_header((
                "Cookie",
                format!("refresh_token={}", refresh_cookie.clone().unwrap()),
            ))
            .to_request(),
    )
    .await;
    assert!(
        resp.status().is_success(),
        "session GET failed before refresh"
    );
    let csrf_cookie =
        extract_cookie(&resp, "csrf_token").expect("session GET must set the csrf cookie");
    let refresh_cookie = extract_cookie(&resp, "refresh_token").or(refresh_cookie);

    let resp = dispatch!(app, || {
        test::TestRequest::post()
            .uri("/api/v1/auth/refresh")
            .insert_header((
                "Cookie",
                format!(
                    "refresh_token={}; csrf_token={}",
                    refresh_cookie.clone().unwrap(),
                    csrf_cookie
                ),
            ))
            .insert_header(("csrf-token", csrf_cookie.clone()))
    });
    let status = resp.status();
    let next_refresh_cookie = extract_cookie(&resp, "refresh_token");
    let body: Value = test::read_body_json(resp).await;
    println!("Refresh: {} - {:?}", status, body);
    assert!(status.is_success(), "Refresh failed: {:?}", body);
    let refresh_cookie = next_refresh_cookie.or(refresh_cookie);

    let new_token = body["access_token"].as_str().unwrap();
    assert_ne!(access_token, new_token, "token should rotate");

    // --- Step 5: Use new token ---
    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/auth/me")
            .insert_header(("Authorization", format!("Bearer {}", new_token)))
            .to_request(),
    )
    .await;
    assert!(resp.status().is_success());
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["email"], "test@example.com");

    // --- Step 6: Logout ---
    // Logout authenticates with the refresh cookie, so it must carry the CSRF
    // double-submit pair: the SPA sends both (app/plugins/api.ts) and the Nitro
    // proxy forwards them (server/utils/proxy.ts).
    let mut logout_req = test::TestRequest::post()
        .uri("/api/v1/auth/logout")
        .insert_header(("Authorization", format!("Bearer {}", new_token)))
        .to_request();
    if let Some(ref cookie) = refresh_cookie {
        logout_req.headers_mut().insert(
            actix_web::http::header::COOKIE,
            format!("refresh_token={}; csrf_token={}", cookie, csrf_cookie)
                .parse()
                .unwrap(),
        );
    }
    logout_req.headers_mut().insert(
        actix_web::http::header::HeaderName::from_static("csrf-token"),
        csrf_cookie.parse().unwrap(),
    );
    let resp = test::call_service(&app, logout_req).await;
    println!("Logout: {}", resp.status());
    assert!(resp.status().is_success() || resp.status().as_u16() == 204);

    // --- Step 7: The logged-out access token is now revoked ---
    // Logout blacklists the presented token; the JwtAuth middleware wired
    // above enforces the blacklist, so the token must stop working.
    let resp = dispatch!(app, || {
        test::TestRequest::get()
            .uri("/api/v1/auth/me")
            .insert_header(("Authorization", format!("Bearer {}", new_token)))
    });
    assert_eq!(
        resp.status(),
        401,
        "blacklisted access token must be rejected after logout"
    );

    // Do not drop tables here - other tests in the same file need the schema.
    // CI runs `diesel migration run` before tests, and the scheduled migration
    // rollback workflow validates rollback separately.
}

#[actix_web::test]
async fn test_login_invalid_credentials() {
    let db = TestDb::new().await;
    // Schema is already created by diesel migration run in CI.
    // Each test uses its own TestDb pool but shares the same database.

    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });

    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));

    let app = test::init_service(
        App::new()
            .app_data(state)
            .app_data(container)
            .app_data(web::JsonConfig::default().limit(1024 * 1024).error_handler(
                |_error, _request| {
                    backend::errors::AppError::BadRequest("bad request".to_string()).into()
                },
            ))
            .service(
                web::scope("/api/v1/auth").service(backend::controllers::auth_controller::login),
            ),
    )
    .await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({
                "email": "nonexistent@example.com",
                "password": "wrongpassword"
            }))
            .to_request(),
    )
    .await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    println!("Invalid login: {} - {:?}", status, body);
    assert!(
        status.is_client_error(),
        "Expected client error, got {}: {:?}",
        status,
        body
    );

    // db.drop_all_tables().await;
}

#[actix_web::test]
async fn locked_account_cannot_use_session_refresh_or_login() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });

    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));

    let email = format!("locked-{}@example.com", uuid::Uuid::new_v4());
    let password = "StrongPass123!@#";

    let app = test::init_service(
        App::new()
            .app_data(state)
            .app_data(container)
            .service(
                web::scope("/api/v1").service(
                    web::scope("/auth")
                        .wrap(backend::middleware::auth::JwtAuth::new(
                            backend::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                                .with_token_blacklist(Arc::new(
                                    backend::repositories::access_token_blacklist::AccessTokenBlacklist::new(r_pool.clone()),
                                )),
                        ))
                        .service(backend::controllers::auth_controller::register)
                        .service(backend::controllers::auth_controller::login)
                        .service(backend::controllers::auth_controller::session)
                        .service(backend::controllers::auth_controller::refresh),
                ),
            ),
    )
    .await;

    // --- Register + confirm ---
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "password_confirmation": password
            }))
            .to_request(),
    )
    .await;
    let register_status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert!(register_status.is_success(), "Register failed: {:?}", body);
    let user_id = body["user_id"].as_str().unwrap().to_string();

    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::update(users::table.find(UuidType::parse_str(&user_id).unwrap()))
            .set(users::confirmed_at.eq(Some(OffsetDateTime::now_utc())))
            .execute(&mut *conn)
            .await
            .expect("Failed to confirm user email");
    }

    // --- Login (account still healthy) ---
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({ "email": email, "password": password }))
            .to_request(),
    )
    .await;
    let login_status = resp.status();
    let refresh_cookie = extract_cookie(&resp, "refresh_token");
    let login_body: Value = test::read_body_json(resp).await;
    assert!(login_status.is_success(), "Login failed: {:?}", login_body);
    assert!(refresh_cookie.is_some(), "login must set refresh cookie");

    // --- Lock the account (brute-force protection engaged) ---
    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::update(users::table.find(UuidType::parse_str(&user_id).unwrap()))
            .set(users::locked_at.eq(Some(OffsetDateTime::now_utc())))
            .execute(&mut *conn)
            .await
            .expect("Failed to lock user");
    }

    // --- Session with a valid refresh cookie must be rejected ---
    let resp = dispatch!(app, || {
        test::TestRequest::get()
            .uri("/api/v1/auth/session")
            .insert_header((
                "Cookie",
                format!("refresh_token={}", refresh_cookie.clone().unwrap()),
            ))
    });
    assert_eq!(resp.status(), 401, "session must reject a locked account");

    // --- Refresh with a valid refresh cookie must be rejected ---
    let resp = dispatch!(app, || {
        test::TestRequest::post()
            .uri("/api/v1/auth/refresh")
            .insert_header((
                "Cookie",
                format!("refresh_token={}", refresh_cookie.clone().unwrap()),
            ))
    });
    assert_eq!(resp.status(), 401, "refresh must reject a locked account");

    // --- Login with the CORRECT password must return the GENERIC error ---
    // Account-state enumeration resistance: the locked login response must
    // be indistinguishable from a login for a nonexistent user.
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({ "email": email, "password": password }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 401, "locked login must be Unauthorized");
    let locked_body: Value = test::read_body_json(resp).await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({
                "email": format!("no-such-{}@example.com", uuid::Uuid::new_v4()),
                "password": password
            }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 401);
    let unknown_body: Value = test::read_body_json(resp).await;

    assert_eq!(
        locked_body["error"]["message"], unknown_body["error"]["message"],
        "locked-account login must return the same generic message as unknown-user login"
    );
}

#[actix_web::test]
async fn repeated_wrong_passwords_lock_the_account() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });

    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));

    let email = format!("brute-{}@example.com", uuid::Uuid::new_v4());
    let password = "StrongPass123!@#";

    let app = test::init_service(
        App::new()
            .app_data(state)
            .app_data(container)
            .service(
                web::scope("/api/v1").service(
                    web::scope("/auth")
                        .wrap(backend::middleware::auth::JwtAuth::new(
                            backend::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                                .with_token_blacklist(Arc::new(
                                    backend::repositories::access_token_blacklist::AccessTokenBlacklist::new(r_pool.clone()),
                                )),
                        ))
                        .service(backend::controllers::auth_controller::register)
                        .service(backend::controllers::auth_controller::login),
                ),
            ),
    )
    .await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "password_confirmation": password
            }))
            .to_request(),
    )
    .await;
    let register_body: Value = test::read_body_json(resp).await;
    let user_id = register_body["user_id"]
        .as_str()
        .expect("the registered user id")
        .to_string();

    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::update(users::table.find(UuidType::parse_str(&user_id).unwrap()))
            .set(users::confirmed_at.eq(Some(OffsetDateTime::now_utc())))
            .execute(&mut *conn)
            .await
            .expect("Failed to confirm user email");
    }

    // The login handler locks on the tenth failed attempt: the counter and the
    // lock are one statement, so the whole statement has to stay correct.
    for _ in 0..10 {
        let resp = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/api/v1/auth/login")
                .set_json(serde_json::json!({ "email": email, "password": "WrongPass123!@#" }))
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), 401, "a wrong password stays unauthorized");
    }

    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");

        let locked_at: Option<OffsetDateTime> = users::table
            .select(users::locked_at)
            .find(UuidType::parse_str(&user_id).unwrap())
            .first(&mut *conn)
            .await
            .expect("the lock read failed");
        assert!(
            locked_at.is_some(),
            "the tenth failed attempt locks the account"
        );
    }

    // And the correct password no longer opens the session.
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({ "email": email, "password": password }))
            .to_request(),
    )
    .await;
    assert_eq!(
        resp.status(),
        401,
        "a locked account refuses the correct password"
    );
}

#[actix_web::test]
async fn repeated_failures_from_one_ip_do_not_lock_the_account() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });

    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));

    let email = format!("ip-lockout-{}@example.com", uuid::Uuid::new_v4());
    let password = "StrongPass123!@#";
    let attacker_ip = "203.0.115.9:4321";

    let app = test::init_service(
        App::new()
            .app_data(state)
            .app_data(container)
            .service(
                web::scope("/api/v1").service(
                    web::scope("/auth")
                        .wrap(backend::middleware::auth::JwtAuth::new(
                            backend::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                                .with_token_blacklist(Arc::new(
                                    backend::repositories::access_token_blacklist::AccessTokenBlacklist::new(r_pool.clone()),
                                )),
                        ))
                        .service(backend::controllers::auth_controller::register)
                        .service(backend::controllers::auth_controller::login),
                ),
            ),
    )
    .await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "password_confirmation": password
            }))
            .to_request(),
    )
    .await;
    let register_body: Value = test::read_body_json(resp).await;
    let user_id = register_body["user_id"]
        .as_str()
        .expect("the registered user id")
        .to_string();

    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::update(users::table.find(UuidType::parse_str(&user_id).unwrap()))
            .set(users::confirmed_at.eq(Some(OffsetDateTime::now_utc())))
            .execute(&mut *conn)
            .await
            .expect("Failed to confirm user email");
    }

    // A single attacking IP: its failures stop counting toward the account
    // lockout once the per-IP budget is spent, and further attempts from
    // that IP are turned away with 429 instead of locking the victim out.
    let mut statuses = Vec::new();
    for _ in 0..12 {
        let resp = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/api/v1/auth/login")
                .peer_addr(attacker_ip.parse().unwrap())
                .set_json(serde_json::json!({ "email": email, "password": "WrongPass123!@#" }))
                .to_request(),
        )
        .await;
        statuses.push(resp.status().as_u16());
    }
    assert_eq!(
        statuses,
        vec![401, 401, 401, 401, 401, 429, 429, 429, 429, 429, 429, 429],
        "the attacking IP is cut off after its own failure budget"
    );

    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        let locked_at: Option<OffsetDateTime> = users::table
            .select(users::locked_at)
            .find(UuidType::parse_str(&user_id).unwrap())
            .first(&mut *conn)
            .await
            .expect("the lock read failed");
        assert!(
            locked_at.is_none(),
            "one IP's failures must not lock the victim's account"
        );
    }

    // The legitimate user still signs in from another IP.
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .peer_addr("198.51.100.23:4321".parse().unwrap())
            .set_json(serde_json::json!({ "email": email, "password": password }))
            .to_request(),
    )
    .await;
    assert_eq!(
        resp.status(),
        200,
        "the owner still signs in from another IP"
    );
}

#[actix_web::test]
async fn requesting_a_new_magic_link_revokes_earlier_unconsumed_tokens() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });

    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));

    let email = format!("magic-supersede-{}@example.com", uuid::Uuid::new_v4());
    let password = "StrongPass123!@#";

    let app = test::init_service(
        App::new()
            .app_data(state)
            .app_data(container)
            .service(
                web::scope("/api/v1").service(
                    web::scope("/auth")
                        .wrap(backend::middleware::auth::JwtAuth::new(
                            backend::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                                .with_token_blacklist(Arc::new(
                                    backend::repositories::access_token_blacklist::AccessTokenBlacklist::new(r_pool.clone()),
                                )),
                        ))
                        .service(backend::controllers::auth_controller::register)
                        .service(backend::controllers::auth_controller::request_magic_link),
                ),
            ),
    )
    .await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "password_confirmation": password
            }))
            .to_request(),
    )
    .await;
    let register_body: Value = test::read_body_json(resp).await;
    let user_uuid = UuidType::parse_str(
        register_body["user_id"]
            .as_str()
            .expect("the registered user id"),
    )
    .unwrap();

    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::update(users::table.find(user_uuid))
            .set(users::confirmed_at.eq(Some(OffsetDateTime::now_utc())))
            .execute(&mut *conn)
            .await
            .expect("Failed to confirm user email");
    }

    for _ in 0..2 {
        let resp = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/api/v1/auth/magic-link")
                .set_json(serde_json::json!({ "email": email }))
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), 200, "magic link request succeeds");
    }

    let mut conn = db.pool().get().await.expect("Failed to get connection");
    let unconsumed: i64 = backend::db::schema::magic_link_tokens::table
        .filter(backend::db::schema::magic_link_tokens::user_id.eq(user_uuid))
        .filter(backend::db::schema::magic_link_tokens::consumed_at.is_null())
        .count()
        .get_result(&mut *conn)
        .await
        .expect("unconsumed token count failed");
    assert_eq!(
        unconsumed, 1,
        "only the newest magic link stays valid; earlier unconsumed tokens are revoked"
    );
}

#[actix_web::test]
async fn duplicate_registration_answers_like_success() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });

    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));

    let email = format!("dup-register-{}@example.com", uuid::Uuid::new_v4());
    let password = "StrongPass123!@#";

    let app = test::init_service(
        App::new()
            .app_data(state)
            .app_data(container)
            .service(
                web::scope("/api/v1").service(
                    web::scope("/auth")
                        .wrap(backend::middleware::auth::JwtAuth::new(
                            backend::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                                .with_token_blacklist(Arc::new(
                                    backend::repositories::access_token_blacklist::AccessTokenBlacklist::new(r_pool.clone()),
                                )),
                        ))
                        .service(backend::controllers::auth_controller::register),
                ),
            ),
    )
    .await;

    let first = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "password_confirmation": password
            }))
            .to_request(),
    )
    .await;
    assert_eq!(first.status(), 201, "the first registration succeeds");
    let first_body: Value = test::read_body_json(first).await;

    let second = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "password_confirmation": password
            }))
            .to_request(),
    )
    .await;
    assert_eq!(
        second.status(),
        201,
        "a duplicate registration answers exactly like a success (no enumeration)"
    );
    let second_body: Value = test::read_body_json(second).await;
    assert_eq!(second_body["message"], first_body["message"]);
    assert!(second_body["user_id"].is_string(), "same response shape");
}

#[actix_web::test]
async fn resend_confirmation_reissues_token_for_unconfirmed_user_only() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });
    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));

    let email = format!("resend-confirm-{}@example.com", uuid::Uuid::new_v4());
    let password = "StrongPass123!@#";

    let app = test::init_service(
        App::new()
            .app_data(state)
            .app_data(container)
            .service(
                web::scope("/api/v1").service(
                    web::scope("/auth")
                        .wrap(backend::middleware::auth::JwtAuth::new(
                            backend::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                                .with_token_blacklist(Arc::new(
                                    backend::repositories::access_token_blacklist::AccessTokenBlacklist::new(r_pool.clone()),
                                )),
                        ))
                        .service(backend::controllers::auth_controller::register)
                        .service(backend::controllers::auth_controller::resend_confirmation),
                ),
            ),
    )
    .await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "password_confirmation": password
            }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 201, "registration succeeds");
    let register_body: Value = test::read_body_json(resp).await;
    let user_uuid =
        UuidType::parse_str(register_body["user_id"].as_str().expect("user id")).unwrap();

    let digest_of = |pool: &TestDb| {
        let pool = pool.pool().clone();
        async move {
            let mut conn = pool.get().await.expect("Failed to get connection");
            users::table
                .select(users::confirmation_token_digest)
                .find(user_uuid)
                .first::<Option<String>>(&mut *conn)
                .await
                .expect("digest read failed")
        }
    };
    let before = digest_of(&db).await.expect("digest set at registration");

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/resend-confirmation")
            .set_json(serde_json::json!({ "email": email }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200, "resend answers uniformly");
    let resend_body: Value = test::read_body_json(resp).await;

    let after = digest_of(&db).await.expect("digest still set");
    assert_ne!(before, after, "resend issues a fresh confirmation token");

    // Unknown addresses get the byte-identical answer (no enumeration).
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/resend-confirmation")
            .set_json(serde_json::json!({ "email": "nobody@example.com" }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let unknown_body: Value = test::read_body_json(resp).await;
    assert_eq!(
        unknown_body, resend_body,
        "same answer for unknown addresses"
    );
}

#[actix_web::test]
async fn password_change_revokes_existing_access_tokens() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });

    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));

    let email = format!("epoch-{}@example.com", uuid::Uuid::new_v4());
    let password = "StrongPass123!@#";
    let new_password = "NewStrongPass456!@#";

    let app = test::init_service(
        App::new()
            .app_data(state)
            .app_data(container)
            .service(
                web::scope("/api/v1").service(
                    web::scope("/auth")
                        .wrap(backend::middleware::auth::JwtAuth::new(
                            backend::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                                .with_token_blacklist(Arc::new(
                                    backend::repositories::access_token_blacklist::AccessTokenBlacklist::new(r_pool.clone()),
                                )),
                        ))
                        .service(backend::controllers::auth_controller::register)
                        .service(backend::controllers::auth_controller::login)
                        .service(backend::controllers::auth_controller::me)
                        .service(backend::controllers::auth_controller::change_password),
                ),
            ),
    )
    .await;

    // --- Register + confirm ---
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "password_confirmation": password
            }))
            .to_request(),
    )
    .await;
    let register_status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert!(register_status.is_success(), "Register failed: {:?}", body);
    let user_id = body["user_id"].as_str().unwrap().to_string();

    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::update(users::table.find(UuidType::parse_str(&user_id).unwrap()))
            .set(users::confirmed_at.eq(Some(OffsetDateTime::now_utc())))
            .execute(&mut *conn)
            .await
            .expect("Failed to confirm user email");
    }

    // --- Login ---
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({ "email": email, "password": password }))
            .to_request(),
    )
    .await;
    assert!(resp.status().is_success(), "Login failed");
    let body: Value = test::read_body_json(resp).await;
    let access_token = body["access_token"].as_str().unwrap().to_string();

    // The token works before the credential change.
    let resp = dispatch!(app, || {
        test::TestRequest::get()
            .uri("/api/v1/auth/me")
            .insert_header(("Authorization", format!("Bearer {}", access_token)))
    });
    assert_eq!(resp.status(), 200, "token must work before change-password");

    // The credential epoch is recorded in whole seconds and the token's iat
    // is compared against it with a strict less-than, so a change landing in
    // the same second as the login would not revoke the token (the check
    // treats them as simultaneous). Cross a second boundary first: a fast
    // runner completes this whole flow in milliseconds, which would make the
    // assertion below flaky on exactly that edge.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;

    // --- Change password ---
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/change-password")
            .insert_header(("Authorization", format!("Bearer {}", access_token)))
            .set_json(serde_json::json!({
                "current_password": password,
                "new_password": new_password,
                "password_confirmation": new_password
            }))
            .to_request(),
    )
    .await;
    let change_status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert!(
        change_status.is_success(),
        "change-password failed: {:?}",
        body
    );

    // --- The pre-change access token must now be rejected ---
    let resp = dispatch!(app, || {
        test::TestRequest::get()
            .uri("/api/v1/auth/me")
            .insert_header(("Authorization", format!("Bearer {}", access_token)))
    });
    assert_eq!(
        resp.status(),
        401,
        "pre-change access token must be rejected after password change"
    );
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        body["error"]["code"], "TOKEN_REVOKED",
        "epoch revocation must report TOKEN_REVOKED (frontend skips refresh retry on it)"
    );
}

#[actix_web::test]
async fn test_health_endpoint() {
    let db = TestDb::new().await;
    // Schema is already created by diesel migration run in CI.
    let r_pool = redis_pool();

    let config = Arc::new(test_config());
    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });

    let app = test::init_service(App::new().app_data(state).service(
        web::scope("/api/v1").service(backend::controllers::health_controller::health_check),
    ))
    .await;

    let resp = test::call_service(
        &app,
        test::TestRequest::get().uri("/api/v1/health").to_request(),
    )
    .await;
    assert!(resp.status().is_success());
}

fn totp_code(secret_base32: &str) -> String {
    use totp_rs::{Algorithm, Secret, TOTP};

    let totp = TOTP::new(
        Algorithm::SHA256,
        6,
        1,
        30,
        Secret::Encoded(secret_base32.to_string())
            .to_bytes()
            .expect("the setup secret decodes"),
        None,
        "".to_string(),
    )
    .expect("the totp helper builds");
    totp.generate_current().expect("the code generates")
}

#[actix_web::test]
async fn existing_access_token_is_refused_after_lockout_on_me_and_profile() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });
    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));
    let blacklist = Arc::new(
        backend::repositories::access_token_blacklist::AccessTokenBlacklist::new(r_pool.clone()),
    );

    let email = format!("locked-token-{}@example.com", uuid::Uuid::new_v4());
    let password = "StrongPass123!@#";

    let app = test::init_service(
        App::new().app_data(state).app_data(container).service(
            web::scope("/api/v1")
                .wrap(backend::middleware::auth::JwtAuth::new(
                    backend::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                        .with_token_blacklist(blacklist),
                ))
                .service(
                    web::scope("/auth")
                        .service(backend::controllers::auth_controller::register)
                        .service(backend::controllers::auth_controller::login)
                        .service(backend::controllers::auth_controller::me),
                )
                .service(backend::controllers::profile_controller::find_own_profile),
        ),
    )
    .await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "password_confirmation": password
            }))
            .to_request(),
    )
    .await;
    let body: Value = test::read_body_json(resp).await;
    assert!(body["user_id"].is_string(), "register failed: {body:?}");
    let user_id = body["user_id"].as_str().unwrap().to_string();

    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::update(users::table.find(UuidType::parse_str(&user_id).unwrap()))
            .set(users::confirmed_at.eq(Some(OffsetDateTime::now_utc())))
            .execute(&mut *conn)
            .await
            .expect("Failed to confirm user email");
    }

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({ "email": email, "password": password }))
            .to_request(),
    )
    .await;
    let status = resp.status();
    let login_body: Value = test::read_body_json(resp).await;
    assert_eq!(status, 200, "login failed: {login_body:?}");
    let access_token = login_body["access_token"]
        .as_str()
        .expect("token")
        .to_string();

    let bearer = |uri: &'static str| {
        test::TestRequest::get()
            .uri(uri)
            .insert_header((
                actix_web::http::header::AUTHORIZATION,
                format!("Bearer {access_token}"),
            ))
            .to_request()
    };
    assert_eq!(
        test::call_service(&app, bearer("/api/v1/auth/me"))
            .await
            .status(),
        200,
        "the fresh token reads /me"
    );

    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::update(users::table.find(UuidType::parse_str(&user_id).unwrap()))
            .set(users::locked_at.eq(Some(OffsetDateTime::now_utc())))
            .execute(&mut *conn)
            .await
            .expect("Failed to lock user");
    }

    assert_eq!(
        test::call_service(&app, bearer("/api/v1/auth/me"))
            .await
            .status(),
        401,
        "a locked account's token must not read capabilities"
    );
    assert_eq!(
        test::call_service(&app, bearer("/api/v1/profile"))
            .await
            .status(),
        401,
        "a locked account's token must not read the profile"
    );
}

#[actix_web::test]
async fn repeated_wrong_current_passwords_lock_the_account() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });
    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));

    let email = format!("change-brute-{}@example.com", uuid::Uuid::new_v4());
    let password = "StrongPass123!@#";

    let app = test::init_service(
        App::new().app_data(state).app_data(container).service(
            web::scope("/api/v1").service(
                web::scope("/auth")
                    .wrap(backend::middleware::auth::JwtAuth::new(
                        backend::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                            .with_token_blacklist(Arc::new(
                                backend::repositories::access_token_blacklist::AccessTokenBlacklist::new(r_pool.clone()),
                            )),
                    ))
                    .service(backend::controllers::auth_controller::register)
                    .service(backend::controllers::auth_controller::login)
                    .service(backend::controllers::auth_controller::change_password),
            ),
        ),
    )
    .await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "password_confirmation": password
            }))
            .to_request(),
    )
    .await;
    let body: Value = test::read_body_json(resp).await;
    let user_id = body["user_id"].as_str().expect("register").to_string();

    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::update(users::table.find(UuidType::parse_str(&user_id).unwrap()))
            .set(users::confirmed_at.eq(Some(OffsetDateTime::now_utc())))
            .execute(&mut *conn)
            .await
            .expect("Failed to confirm user email");
    }

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({ "email": email, "password": password }))
            .to_request(),
    )
    .await;
    let login_body: Value = test::read_body_json(resp).await;
    let access_token = login_body["access_token"]
        .as_str()
        .expect("token")
        .to_string();

    for _ in 0..10 {
        let resp = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/api/v1/auth/change-password")
                .insert_header((
                    actix_web::http::header::AUTHORIZATION,
                    format!("Bearer {access_token}"),
                ))
                .set_json(serde_json::json!({
                    "current_password": "WrongPass123!@#",
                    "new_password": "NewStrongPass123!@#",
                    "password_confirmation": "NewStrongPass123!@#"
                }))
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), 401, "a wrong current password is refused");
    }

    // The failures counted toward lockout: even the correct password is
    // refused now.
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({ "email": email, "password": password }))
            .to_request(),
    )
    .await;
    assert_eq!(
        resp.status(),
        401,
        "repeated wrong current passwords must lock the account"
    );
}

#[actix_web::test]
async fn totp_code_cannot_be_replayed_for_a_second_login() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });
    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));

    let email = format!("totp-replay-{}@example.com", uuid::Uuid::new_v4());
    let password = "StrongPass123!@#";

    let app = test::init_service(
        App::new().app_data(state).app_data(container).service(
            web::scope("/api/v1").service(
                web::scope("/auth")
                    .wrap(backend::middleware::auth::JwtAuth::new(
                        backend::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                            .with_token_blacklist(Arc::new(
                                backend::repositories::access_token_blacklist::AccessTokenBlacklist::new(r_pool.clone()),
                            )),
                    ))
                    .service(backend::controllers::auth_controller::register)
                    .service(backend::controllers::auth_controller::login)
                    .service(backend::controllers::auth_controller::setup_2fa)
                    .service(backend::controllers::auth_controller::enable_2fa),
            ),
        ),
    )
    .await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "password_confirmation": password
            }))
            .to_request(),
    )
    .await;
    let body: Value = test::read_body_json(resp).await;
    let user_id = body["user_id"].as_str().expect("register").to_string();

    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::update(users::table.find(UuidType::parse_str(&user_id).unwrap()))
            .set(users::confirmed_at.eq(Some(OffsetDateTime::now_utc())))
            .execute(&mut *conn)
            .await
            .expect("Failed to confirm user email");
    }

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({ "email": email, "password": password }))
            .to_request(),
    )
    .await;
    let login_body: Value = test::read_body_json(resp).await;
    let first_token = login_body["access_token"]
        .as_str()
        .expect("token")
        .to_string();

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/2fa/setup")
            .insert_header((
                actix_web::http::header::AUTHORIZATION,
                format!("Bearer {first_token}"),
            ))
            .set_json(serde_json::json!({}))
            .to_request(),
    )
    .await;
    let setup_body: Value = test::read_body_json(resp).await;
    let secret = setup_body["secret"]
        .as_str()
        .expect("setup secret")
        .to_string();

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/2fa/enable")
            .insert_header((
                actix_web::http::header::AUTHORIZATION,
                format!("Bearer {first_token}"),
            ))
            .set_json(serde_json::json!({ "otp_code": totp_code(&secret) }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200, "enable failed");

    let code = totp_code(&secret);
    let first_login = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "otp_code": code
            }))
            .to_request(),
    )
    .await;
    assert_eq!(
        first_login.status(),
        200,
        "the first login with the code succeeds"
    );

    let replay = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "otp_code": code
            }))
            .to_request(),
    )
    .await;
    assert_eq!(
        replay.status(),
        401,
        "the same TOTP code cannot be replayed for a second login"
    );
}

#[actix_web::test]
async fn repeated_wrong_disable_codes_lock_the_account_and_revoke_the_token() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });
    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));

    let email = format!("disable-brute-{}@example.com", uuid::Uuid::new_v4());
    let password = "StrongPass123!@#";

    let app = test::init_service(
        App::new().app_data(state).app_data(container).service(
            web::scope("/api/v1").service(
                web::scope("/auth")
                    .wrap(backend::middleware::auth::JwtAuth::new(
                        backend::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                            .with_token_blacklist(Arc::new(
                                backend::repositories::access_token_blacklist::AccessTokenBlacklist::new(r_pool.clone()),
                            )),
                    ))
                    .service(backend::controllers::auth_controller::register)
                    .service(backend::controllers::auth_controller::login)
                    .service(backend::controllers::auth_controller::me)
                    .service(backend::controllers::auth_controller::setup_2fa)
                    .service(backend::controllers::auth_controller::enable_2fa)
                    .service(backend::controllers::auth_controller::disable_2fa),
            ),
        ),
    )
    .await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "password_confirmation": password
            }))
            .to_request(),
    )
    .await;
    let body: Value = test::read_body_json(resp).await;
    let user_id = body["user_id"].as_str().expect("register").to_string();

    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::update(users::table.find(UuidType::parse_str(&user_id).unwrap()))
            .set(users::confirmed_at.eq(Some(OffsetDateTime::now_utc())))
            .execute(&mut *conn)
            .await
            .expect("Failed to confirm user email");
    }

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({ "email": email, "password": password }))
            .to_request(),
    )
    .await;
    let login_body: Value = test::read_body_json(resp).await;
    let first_token = login_body["access_token"]
        .as_str()
        .expect("token")
        .to_string();

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/2fa/setup")
            .insert_header((
                actix_web::http::header::AUTHORIZATION,
                format!("Bearer {first_token}"),
            ))
            .set_json(serde_json::json!({}))
            .to_request(),
    )
    .await;
    let status = resp.status();
    let setup_body: Value = test::read_body_json(resp).await;
    assert_eq!(status, 200, "setup failed: {setup_body:?}");
    let secret = setup_body["secret"]
        .as_str()
        .expect("setup secret")
        .to_string();

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/2fa/enable")
            .insert_header((
                actix_web::http::header::AUTHORIZATION,
                format!("Bearer {first_token}"),
            ))
            .set_json(serde_json::json!({ "otp_code": totp_code(&secret) }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200, "enable failed");

    // Enabling revoked the first token; log in again with the second factor.
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "otp_code": totp_code(&secret)
            }))
            .to_request(),
    )
    .await;
    let status = resp.status();
    let login_body: Value = test::read_body_json(resp).await;
    assert_eq!(status, 200, "second login failed: {login_body:?}");
    let access_token = login_body["access_token"]
        .as_str()
        .expect("token")
        .to_string();

    for _ in 0..10 {
        let resp = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/api/v1/auth/2fa/disable")
                .insert_header((
                    actix_web::http::header::AUTHORIZATION,
                    format!("Bearer {access_token}"),
                ))
                .set_json(serde_json::json!({ "otp_code": "000000" }))
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), 401, "a wrong disable code is refused");
    }

    // The failures locked the account and revoked its outstanding token.
    // A revoked token surfaces as a service error, hence dispatch!.
    let resp = dispatch!(app, || {
        test::TestRequest::get()
            .uri("/api/v1/auth/me")
            .insert_header((
                actix_web::http::header::AUTHORIZATION,
                format!("Bearer {access_token}"),
            ))
    });
    assert_eq!(
        resp.status(),
        401,
        "the pre-lock token must be revoked when the lockout engages"
    );

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "otp_code": totp_code(&secret)
            }))
            .to_request(),
    )
    .await;
    assert_eq!(
        resp.status(),
        401,
        "even valid credentials are refused while locked"
    );
}

#[actix_web::test]
async fn setup_again_clears_the_enabled_flag_until_reconfirmed() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });
    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));

    let email = format!("setup-again-{}@example.com", uuid::Uuid::new_v4());
    let password = "StrongPass123!@#";

    let app = test::init_service(
        App::new().app_data(state).app_data(container).service(
            web::scope("/api/v1").service(
                web::scope("/auth")
                    .wrap(backend::middleware::auth::JwtAuth::new(
                        backend::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                            .with_token_blacklist(Arc::new(
                                backend::repositories::access_token_blacklist::AccessTokenBlacklist::new(r_pool.clone()),
                            )),
                    ))
                    .service(backend::controllers::auth_controller::register)
                    .service(backend::controllers::auth_controller::login)
                    .service(backend::controllers::auth_controller::setup_2fa)
                    .service(backend::controllers::auth_controller::enable_2fa),
            ),
        ),
    )
    .await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "password_confirmation": password
            }))
            .to_request(),
    )
    .await;
    let body: Value = test::read_body_json(resp).await;
    let user_id = body["user_id"].as_str().expect("register").to_string();

    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::update(users::table.find(UuidType::parse_str(&user_id).unwrap()))
            .set(users::confirmed_at.eq(Some(OffsetDateTime::now_utc())))
            .execute(&mut *conn)
            .await
            .expect("Failed to confirm user email");
    }

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({ "email": email, "password": password }))
            .to_request(),
    )
    .await;
    let login_body: Value = test::read_body_json(resp).await;
    let first_token = login_body["access_token"]
        .as_str()
        .expect("token")
        .to_string();

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/2fa/setup")
            .insert_header((
                actix_web::http::header::AUTHORIZATION,
                format!("Bearer {first_token}"),
            ))
            .set_json(serde_json::json!({}))
            .to_request(),
    )
    .await;
    let status = resp.status();
    let setup_body: Value = test::read_body_json(resp).await;
    assert_eq!(status, 200, "setup failed: {setup_body:?}");
    let secret = setup_body["secret"]
        .as_str()
        .expect("setup secret")
        .to_string();

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/2fa/enable")
            .insert_header((
                actix_web::http::header::AUTHORIZATION,
                format!("Bearer {first_token}"),
            ))
            .set_json(serde_json::json!({ "otp_code": totp_code(&secret) }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200, "enable failed");

    // Logging in again (enable revoked the first token) and starting
    // setup over returns the account to the not-enabled state until the
    // new secret is confirmed: the old enrollment must not keep working
    // against a secret that has already been replaced.
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "otp_code": totp_code(&secret)
            }))
            .to_request(),
    )
    .await;
    let status = resp.status();
    let login_body: Value = test::read_body_json(resp).await;
    assert_eq!(status, 200, "second login failed: {login_body:?}");
    let second_token = login_body["access_token"]
        .as_str()
        .expect("token")
        .to_string();

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/2fa/setup")
            .insert_header((
                actix_web::http::header::AUTHORIZATION,
                format!("Bearer {second_token}"),
            ))
            .set_json(serde_json::json!({ "otp_code": totp_code(&secret) }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200, "second setup failed");

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({ "email": email, "password": password }))
            .to_request(),
    )
    .await;
    assert_eq!(
        resp.status(),
        200,
        "after a fresh setup the account is not enabled until reconfirmed"
    );
}

#[actix_web::test]
async fn an_expired_confirmation_token_is_refused() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });
    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));

    let email = format!("expired-confirm-{}@example.com", uuid::Uuid::new_v4());
    let password = "StrongPass123!@#";

    let app = test::init_service(
        App::new().app_data(state).app_data(container).service(
            web::scope("/api/v1").service(
                web::scope("/auth")
                    .wrap(backend::middleware::auth::JwtAuth::new(
                        backend::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                            .with_token_blacklist(Arc::new(
                                backend::repositories::access_token_blacklist::AccessTokenBlacklist::new(r_pool.clone()),
                            )),
                    ))
                    .service(backend::controllers::auth_controller::register)
                    .service(backend::controllers::auth_controller::confirm),
            ),
        ),
    )
    .await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "password_confirmation": password
            }))
            .to_request(),
    )
    .await;
    let body: Value = test::read_body_json(resp).await;
    let user_id = body["user_id"].as_str().expect("register").to_string();

    // Plant a known token, backdated beyond the documented 24h lifetime.
    let plain_token = format!("confirm-token-{}", UuidType::new_v4());
    let digest =
        backend::services::token_service::hash_token(&plain_token, &config.refresh_token_hash_salt);
    let stale_sent_at = OffsetDateTime::now_utc() - time::Duration::hours(25);
    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::update(users::table.find(UuidType::parse_str(&user_id).unwrap()))
            .set((
                users::confirmation_token_digest.eq(Some(digest)),
                users::confirmation_sent_at.eq(Some(stale_sent_at)),
            ))
            .execute(&mut *conn)
            .await
            .expect("plant the stale confirmation token");
    }

    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri(format!("/api/v1/auth/confirm?token={plain_token}").as_str())
            .to_request(),
    )
    .await;
    assert_eq!(
        resp.status(),
        400,
        "a confirmation token older than its lifetime must be refused"
    );
}

#[actix_web::test]
async fn a_new_login_revokes_the_previous_session() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });
    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));

    let email = format!("relogin-{}@example.com", uuid::Uuid::new_v4());
    let password = "StrongPass123!@#";

    let app = test::init_service(
        App::new().app_data(state).app_data(container).service(
            web::scope("/api/v1").service(
                web::scope("/auth")
                    .wrap(backend::middleware::auth::JwtAuth::new(
                        backend::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                            .with_token_blacklist(Arc::new(
                                backend::repositories::access_token_blacklist::AccessTokenBlacklist::new(r_pool.clone()),
                            )),
                    ))
                    .service(backend::controllers::auth_controller::register)
                    .service(backend::controllers::auth_controller::login)
                    .service(backend::controllers::auth_controller::refresh)
                    .service(backend::controllers::auth_controller::me),
            ),
        ),
    )
    .await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "password_confirmation": password
            }))
            .to_request(),
    )
    .await;
    let body: Value = test::read_body_json(resp).await;
    let user_id = body["user_id"].as_str().expect("register").to_string();

    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::update(users::table.find(UuidType::parse_str(&user_id).unwrap()))
            .set(users::confirmed_at.eq(Some(OffsetDateTime::now_utc())))
            .execute(&mut *conn)
            .await
            .expect("Failed to confirm user email");
    }

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({ "email": email, "password": password }))
            .to_request(),
    )
    .await;
    let status = resp.status();
    let first_cookie = extract_cookie(&resp, "refresh_token").expect("first cookie");
    let first_body: Value = test::read_body_json(resp).await;
    assert_eq!(status, 200, "first login failed: {first_body:?}");
    let first_token = first_body["access_token"]
        .as_str()
        .expect("token")
        .to_string();

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({ "email": email, "password": password }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200, "second login failed");

    // The first session is dead: its refresh cookie no longer rotates,
    // and its access token no longer reads capabilities.
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/refresh")
            .insert_header(("Cookie", format!("refresh_token={first_cookie}")))
            .to_request(),
    )
    .await;
    assert_eq!(
        resp.status(),
        401,
        "a fresh login must revoke the previous session's refresh token"
    );

    let resp = dispatch!(app, || {
        test::TestRequest::get()
            .uri("/api/v1/auth/me")
            .insert_header((
                actix_web::http::header::AUTHORIZATION,
                format!("Bearer {first_token}"),
            ))
    });
    assert_eq!(
        resp.status(),
        401,
        "a fresh login must revoke the previous session's access token"
    );
}

#[actix_web::test]
async fn logout_revokes_every_session_of_the_user() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = Arc::new(test_config());
    let r_pool = redis_pool();

    let state = web::Data::new(backend::AppState {
        db: db.pool().clone(),
        redis: r_pool.clone(),
        config: config.clone(),
        metrics: Arc::new(backend::services::metrics_service::MetricsRegistry::new()),
        ws: backend::ws::WsRedisState::new(r_pool.clone(), backend::ws::WsLimits::default()),
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        otel_provider: None,
    });
    let container = web::Data::new(backend::repositories::AppContainer::new(
        db.pool().clone(),
        r_pool.clone(),
        (*config).clone(),
    ));

    let email = format!("logout-all-{}@example.com", uuid::Uuid::new_v4());
    let password = "StrongPass123!@#";

    let app = test::init_service(
        App::new().app_data(state).app_data(container).service(
            web::scope("/api/v1").service(
                web::scope("/auth")
                    .wrap(backend::middleware::auth::JwtAuth::new(
                        backend::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                            .with_token_blacklist(Arc::new(
                                backend::repositories::access_token_blacklist::AccessTokenBlacklist::new(r_pool.clone()),
                            )),
                    ))
                    .service(backend::controllers::auth_controller::register)
                    .service(backend::controllers::auth_controller::login)
                    .service(backend::controllers::auth_controller::refresh)
                    .service(backend::controllers::auth_controller::logout)
                    .service(backend::controllers::auth_controller::verify_magic_link),
            ),
        ),
    )
    .await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .set_json(serde_json::json!({
                "email": email,
                "password": password,
                "password_confirmation": password
            }))
            .to_request(),
    )
    .await;
    let body: Value = test::read_body_json(resp).await;
    let user_id = body["user_id"].as_str().expect("register").to_string();
    let user_uuid = UuidType::parse_str(&user_id).unwrap();

    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::update(users::table.find(user_uuid))
            .set(users::confirmed_at.eq(Some(OffsetDateTime::now_utc())))
            .execute(&mut *conn)
            .await
            .expect("Failed to confirm user email");
    }

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({ "email": email, "password": password }))
            .to_request(),
    )
    .await;
    let status = resp.status();
    let first_cookie = extract_cookie(&resp, "refresh_token").expect("first cookie");
    let login_body: Value = test::read_body_json(resp).await;
    assert_eq!(status, 200, "login failed: {login_body:?}");
    let first_token = login_body["access_token"]
        .as_str()
        .expect("token")
        .to_string();

    // A second, independently-minted refresh row for the same user (as a
    // second device would hold), bypassing the login flow.
    let second_plain = format!("second-device-{}", UuidType::new_v4());
    let second_hash = backend::services::token_service::hash_token(
        &second_plain,
        &config.refresh_token_hash_salt,
    );
    let now = OffsetDateTime::now_utc();
    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::insert_into(backend::db::schema::refresh_tokens::table)
            .values(backend::models::refresh_token::NewRefreshToken {
                id: UuidType::new_v4(),
                user_id: user_uuid,
                token_hash: second_hash,
                device_info: None,
                ip_address: None,
                expires_at: now + time::Duration::days(30),
                created_at: now,
                updated_at: now,
            })
            .execute(&mut *conn)
            .await
            .expect("second refresh row insert");
    }

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/logout")
            .insert_header((
                actix_web::http::header::AUTHORIZATION,
                format!("Bearer {first_token}"),
            ))
            .insert_header(("Cookie", format!("refresh_token={first_cookie}")))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200, "logout succeeds");

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/refresh")
            .insert_header(("Cookie", format!("refresh_token={second_plain}")))
            .to_request(),
    )
    .await;
    assert_eq!(
        resp.status(),
        401,
        "logout must revoke the user's other sessions too"
    );

    // A magic-link login supersedes the password session the same way.
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .set_json(serde_json::json!({ "email": email, "password": password }))
            .to_request(),
    )
    .await;
    let status = resp.status();
    let password_cookie = extract_cookie(&resp, "refresh_token").expect("password cookie");
    let _: Value = test::read_body_json(resp).await;
    assert_eq!(status, 200, "password login failed");

    let magic_plain = format!("magic-{}", UuidType::new_v4());
    let magic_digest =
        backend::services::token_service::hash_token(&magic_plain, &config.refresh_token_hash_salt);
    {
        let mut conn = db.pool().get().await.expect("Failed to get connection");
        diesel::insert_into(backend::db::schema::magic_link_tokens::table)
            .values(backend::models::magic_link_token::NewMagicLinkToken {
                user_id: user_uuid,
                token_digest: magic_digest,
                request_ip: None,
                user_agent: None,
                expires_at: OffsetDateTime::now_utc() + time::Duration::minutes(15),
                consumed_at: None,
                created_at: OffsetDateTime::now_utc(),
            })
            .execute(&mut *conn)
            .await
            .expect("magic token insert");
    }

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/magic-link/verify")
            .set_json(serde_json::json!({ "token": magic_plain }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200, "magic-link verify succeeds");

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/refresh")
            .insert_header(("Cookie", format!("refresh_token={password_cookie}")))
            .to_request(),
    )
    .await;
    assert_eq!(
        resp.status(),
        401,
        "a magic-link login must revoke the previous password session"
    );
}
