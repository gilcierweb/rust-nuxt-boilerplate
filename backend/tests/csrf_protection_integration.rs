//! Integration tests for CSRF protection middleware.
//!
//! Verifies:
//! - Bearer token skips CSRF check (SPA token auth)
//! - POST without Bearer and without CSRF token → 403
//! - POST with valid CSRF token → passes
//! - GET sets CSRF cookie
//! - Excluded paths (login, register, webhooks) skip CSRF
//! - Cookie auth paths enforce CSRF even with Bearer token

use actix_web::http::StatusCode;
use actix_web::{App, HttpRequest, test, web};
use backend::config::AppConfig;
use backend::middleware::csrf_protection::CsrfProtection;

/// A properly signed access token for the test config.
fn bearer_token(config: &AppConfig) -> String {
    backend::middleware::auth::create_token(
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
        1,
        &config.jwt_secret,
        3600,
        &config.jwt_audience,
    )
    .expect("mint test token")
}

fn make_config() -> AppConfig {
    // The environment is a lookup the test names: no process env mutation, so
    // the helper is safe whatever the test thread count is.
    let vars = [
        (
            "CSRF_SECRET_KEY",
            "test-csrf-secret-key-for-integration-tests-32b!",
        ),
        (
            "JWT_SECRET",
            "test-jwt-secret-key-for-integration-tests-32b!",
        ),
        ("DATABASE_URL", "postgres://localhost/test"),
        ("MASTER_KEY", "test-master-key-for-integration-tests-32b!"),
        (
            "BLIND_INDEX_KEY",
            "test-blind-index-key-for-integration-tests-32b!",
        ),
        (
            "REFRESH_TOKEN_HASH_SALT",
            "test-refresh-token-hash-salt-for-integration-32b!",
        ),
    ];

    AppConfig::from_lookup(|key| {
        vars.iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| (*value).to_string())
    })
    .expect("failed to build test config")
}

async fn state_changing_handler(_req: HttpRequest) -> actix_web::HttpResponse {
    actix_web::HttpResponse::Ok().body("ok")
}

async fn get_handler(_req: HttpRequest) -> actix_web::HttpResponse {
    actix_web::HttpResponse::Ok().body("ok")
}

#[actix_web::test]
async fn post_with_bearer_skips_csrf() {
    let config = make_config();
    let token = bearer_token(&config);
    // Override cookie_auth_paths to empty to test Bearer skip behavior
    let csrf = CsrfProtection::new(vec![]).with_cookie_auth_paths(vec![]);
    let app = test::init_service(
        App::new().app_data(web::Data::new(config)).service(
            web::scope("/api/v1")
                .wrap(csrf)
                .route("/users/data", web::post().to(state_changing_handler)),
        ),
    )
    .await;

    let req = test::TestRequest::post()
        .uri("/api/v1/users/data")
        .insert_header(("authorization", format!("Bearer {token}")))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[actix_web::test]
async fn post_with_unverified_bearer_does_not_skip_csrf() {
    let config = make_config();
    let csrf = CsrfProtection::new(vec![]).with_cookie_auth_paths(vec![]);
    let app = test::init_service(
        App::new().app_data(web::Data::new(config)).service(
            web::scope("/api/v1")
                .wrap(csrf)
                .route("/users/data", web::post().to(state_changing_handler)),
        ),
    )
    .await;

    // A Bearer header nobody verified must not suppress the CSRF check:
    // only a token whose signature validates earns the skip.
    let req = test::TestRequest::post()
        .uri("/api/v1/users/data")
        .insert_header(("authorization", "Bearer forged-token"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[actix_web::test]
async fn post_without_bearer_and_without_csrf_returns_403() {
    let config = make_config();
    let app = test::init_service(
        App::new().app_data(web::Data::new(config)).service(
            web::scope("/api/v1")
                .wrap(CsrfProtection::new(vec![]))
                .route("/admin/data", web::post().to(state_changing_handler)),
        ),
    )
    .await;

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/data")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let body: serde_json::Value = test::read_body_json(resp).await;
    assert_eq!(body["error"]["code"], "CSRF_TOKEN_INVALID");
}

#[actix_web::test]
async fn refresh_without_csrf_token_returns_403() {
    let config = make_config();
    let app = test::init_service(
        App::new().app_data(web::Data::new(config)).service(
            web::scope("/api/v1")
                .wrap(CsrfProtection::new(vec![]))
                .route("/auth/refresh", web::post().to(state_changing_handler)),
        ),
    )
    .await;

    // Cookie-authenticated state change: must require a CSRF token even
    // though no Bearer header is present.
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/refresh")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[actix_web::test]
async fn refresh_with_valid_csrf_token_passes() {
    let config = make_config();
    let token = backend::middleware::csrf_protection::generate_csrf_token(&config.csrf_secret_key);
    // Bare AppConfig registration: the CSRF middleware resolves its secret
    // from `app_data::<AppConfig>()` (not `Data<AppConfig>`).
    let app = test::init_service(
        App::new().app_data(config).service(
            web::scope("/api/v1")
                .wrap(CsrfProtection::new(vec![]))
                .route("/auth/refresh", web::post().to(state_changing_handler)),
        ),
    )
    .await;

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/refresh")
        .insert_header(("csrf-token", token.clone()))
        .insert_header(("Cookie", format!("csrf_token={}", token)))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[actix_web::test]
async fn logout_without_csrf_token_returns_403() {
    let config = make_config();
    let app = test::init_service(
        App::new().app_data(web::Data::new(config)).service(
            web::scope("/api/v1")
                .wrap(CsrfProtection::new(vec![]))
                .route("/auth/logout", web::post().to(state_changing_handler)),
        ),
    )
    .await;

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/logout")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[actix_web::test]
async fn login_response_sets_csrf_cookie() {
    // The client-side silent refresh (POST /auth/refresh, no Bearer) needs
    // the csrf cookie right after login — nothing else guarantees a GET
    // before the access token expires. The middleware must therefore emit
    // the csrf cookie on the (excluded) login POST response too.
    let config = make_config();
    let app = test::init_service(
        App::new().app_data(config).service(
            web::scope("/api/v1")
                .wrap(CsrfProtection::new(vec![]))
                .route("/auth/login", web::post().to(state_changing_handler)),
        ),
    )
    .await;

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let set_cookies: Vec<String> = resp
        .headers()
        .get_all("set-cookie")
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();
    assert!(
        set_cookies.iter().any(|c| c.starts_with("csrf_token=")),
        "login response must set the csrf cookie so the SPA can echo it on \
         its next state-changing request; got: {:?}",
        set_cookies
    );
}

#[actix_web::test]
async fn excluded_path_skips_csrf() {
    let config = make_config();
    let app = test::init_service(
        App::new().app_data(web::Data::new(config)).service(
            web::scope("/api/v1")
                .wrap(CsrfProtection::new(vec![]))
                .route("/auth/login", web::post().to(state_changing_handler)),
        ),
    )
    .await;

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[actix_web::test]
async fn forgot_password_alias_skips_csrf() {
    // The recover alias must carry the same CSRF exemption as recover: the
    // forgot-password page is served by the frontend, so a browser reaching
    // the endpoint has no CSRF cookie yet and a check would 403 the request.
    let config = make_config();
    let app = test::init_service(
        App::new().app_data(web::Data::new(config)).service(
            web::scope("/api/v1")
                .wrap(CsrfProtection::new(vec![]))
                .route(
                    "/auth/forgot-password",
                    web::post().to(state_changing_handler),
                ),
        ),
    )
    .await;

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/forgot-password")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[actix_web::test]
async fn get_request_sets_csrf_cookie() {
    let config = make_config();
    let app = test::init_service(
        App::new().app_data(config.clone()).service(
            web::scope("/api/v1")
                .wrap(CsrfProtection::new(vec![]))
                .route("/admin/data", web::get().to(get_handler)),
        ),
    )
    .await;

    let req = test::TestRequest::get()
        .uri("/api/v1/admin/data")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().contains_key("set-cookie"));

    let cookie = resp.headers().get("set-cookie").unwrap().to_str().unwrap();
    assert!(cookie.contains("csrf_token"));
}

#[actix_web::test]
async fn state_changing_request_rotates_csrf_token() {
    let config = make_config();
    let app = test::init_service(
        App::new().app_data(config.clone()).service(
            web::scope("/api/v1")
                .wrap(CsrfProtection::new(vec![]))
                .route("/admin/data", web::post().to(state_changing_handler)),
        ),
    )
    .await;

    // POST with valid CSRF token → CSRF check runs → cookie is rotated
    let token = backend::middleware::csrf_protection::generate_csrf_token(&config.csrf_secret_key);

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/data")
        .insert_header(("csrf-token", token.clone()))
        .cookie(
            actix_web::cookie::Cookie::build("csrf_token", token)
                .path("/")
                .finish(),
        )
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().contains_key("set-cookie"));
}

#[actix_web::test]
async fn cookie_auth_path_enforces_csrf_with_bearer() {
    let config = make_config();
    let csrf =
        CsrfProtection::new(vec![]).with_cookie_auth_paths(vec!["/api/v1/admin".to_string()]);

    let app = test::init_service(
        App::new().app_data(web::Data::new(config)).service(
            web::scope("/api/v1")
                .wrap(csrf)
                .route("/admin/data", web::post().to(state_changing_handler)),
        ),
    )
    .await;

    // Even with Bearer token, cookie auth path enforces CSRF
    let req = test::TestRequest::post()
        .uri("/api/v1/admin/data")
        .insert_header(("authorization", "Bearer test-token"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[actix_web::test]
async fn non_cookie_auth_path_still_skips_csrf_with_bearer() {
    let config = make_config();
    let token = bearer_token(&config);
    // cookie_auth_paths only includes /api/v1/admin, not /api/v1/users
    let csrf =
        CsrfProtection::new(vec![]).with_cookie_auth_paths(vec!["/api/v1/admin".to_string()]);

    let app = test::init_service(
        App::new().app_data(web::Data::new(config)).service(
            web::scope("/api/v1")
                .wrap(csrf)
                .route("/users/data", web::post().to(state_changing_handler)),
        ),
    )
    .await;

    // /api/v1/users is NOT in cookie_auth_paths → a verified Bearer skips CSRF
    let req = test::TestRequest::post()
        .uri("/api/v1/users/data")
        .insert_header(("authorization", format!("Bearer {token}")))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
}
