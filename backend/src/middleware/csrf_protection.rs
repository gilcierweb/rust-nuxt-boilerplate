use std::rc::Rc;

use actix_web::body::BoxBody;
use actix_web::cookie::{Cookie, SameSite};
use actix_web::dev::{Service, ServiceRequest, ServiceResponse, Transform};
use actix_web::http::Method;
use actix_web::{Error as ActixError, HttpResponse};
use futures::future::{LocalBoxFuture, Ready, ready};

use crate::config::AppConfig;

/// CSRF cookie name.
const CSRF_COOKIE_NAME: &str = "csrf_token";

/// CSRF token expiry: 15 minutes.
/// After this, the token is rejected even if the cookie hasn't expired.
const CSRF_TOKEN_EXPIRY_SECS: u64 = 15 * 60;

/// Grace period after rotation: old token is still accepted for 30 seconds.
/// This prevents race conditions from concurrent state-changing requests.
const CSRF_ROTATION_GRACE_SECS: u64 = 30;

/// CSRF protection middleware.
///
/// # Excluded (CSRF-exempt) endpoints
///
/// Only endpoints that are unauthenticated by design skip CSRF:
/// login, register, recover, reset, confirm and webhooks. The
/// cookie-authenticated endpoints — `refresh` and `logout` — REQUIRE a
/// CSRF token: they change session state using credentials (cookies)
/// the browser attaches automatically, which is exactly the CSRF threat
/// model. The SameSite=Lax refresh cookie already blocks cross-site POSTs
/// in modern browsers; the token check adds defense in depth (legacy
/// browsers, SameSite=None deployments via `AUTH_COOKIE_SAME_SITE=none`).
///
/// # Bearer Token Bypass
///
/// Requests carrying a **verified** `Authorization: Bearer <token>` skip
/// CSRF validation entirely (signature, expiry, audience and token use are
/// checked against the configured JWT secrets; an unverified header never
/// earns the skip). This is **correct** for SPA-only deployments where the
/// frontend authenticates exclusively via Bearer tokens (no auth cookies).
///
/// **⚠️ SECURITY WARNING:** Bearer token auth and cookie-based auth are
/// mutually exclusive per-request. If a browser sends both a Bearer token
/// *and* auth cookies (e.g., after a mixed-auth migration, or if XSS steals
/// tokens and injects them alongside cookies), the Bearer token would suppress
/// CSRF checks, leaving cookie-authenticated requests vulnerable to CSRF.
///
/// **Mitigation:** This middleware provides `CSRF_COOKIE_AUTH_PATHS` to mark
/// path prefixes that **must always enforce CSRF**, even when a Bearer token
/// is present. Configure this for any routes that use cookie-based auth
/// (refresh_token, session cookies, etc.).
///
/// # Cookie-Based Auth Paths
///
/// If the frontend ever uses cookies for authentication (SameSite=None,
/// cross-origin, etc.), set `CSRF_COOKIE_AUTH_PATHS` to a comma-separated
/// list of path prefixes that must **always** enforce CSRF, even when a
/// Bearer token is present:
///
/// ```text
/// CSRF_COOKIE_AUTH_PATHS=/api/v1/admin,/api/v1/users
/// ```
///
/// Paths matching any prefix in this list will never bypass CSRF, regardless
/// of the Authorization header.
///
/// **Default for this project:** `/api/v1/admin` is added by default because
/// admin routes use refresh_token cookies alongside JWT Bearer tokens.
/// `CSRF_COOKIE_AUTH_PATHS` **extends** the defaults, never replaces them:
/// an operator adding a custom path must not silently unprotect the
/// session endpoints.
/// Paths that authenticate with the httpOnly `refresh_token` cookie, so a
/// forged cross-site request must never be able to change session state.
/// These are checked even when a verified Bearer token is present: a request
/// that carries both a Bearer token and the session cookies (the SPA's own
/// refresh/logout calls) must still prove it is not a forgery.
const DEFAULT_COOKIE_AUTH_PATHS: &[&str] = &[
    "/api/v1/admin",
    "/api/v1/auth/refresh",
    "/api/v1/auth/refresh/",
    "/api/v1/auth/logout",
    "/api/v1/auth/logout/",
    "/api/v1/auth/session",
    "/api/v1/auth/session/",
];

/// The always-enforce paths: the defaults plus whatever the operator adds
/// via `CSRF_COOKIE_AUTH_PATHS`. The env var extends, never replaces, so a
/// custom entry cannot silently unprotect a default session endpoint.
fn merged_cookie_auth_paths(env_value: Option<&str>) -> Vec<String> {
    let mut paths: Vec<String> = DEFAULT_COOKIE_AUTH_PATHS
        .iter()
        .map(|path| (*path).to_string())
        .collect();
    if let Some(configured) = env_value {
        paths.extend(
            configured
                .split(',')
                .map(|path| path.trim().to_string())
                .filter(|path| !path.is_empty()),
        );
    }
    paths
}

/// True when the request carries a Bearer token whose signature validates
/// against the configured JWT secrets. The secrets come from the app data
/// the host registered: the production `AppContainer`, or a bare `AppConfig`
/// in unit tests. No app data (or no usable token) means not verified, and
/// the CSRF check applies.
fn bearer_token_is_verified(req: &ServiceRequest) -> bool {
    let Some(token) = req
        .headers()
        .get("authorization")
        .and_then(|header| header.to_str().ok())
        .and_then(|header| header.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty())
    else {
        return false;
    };

    use crate::config::app_config::JwtSecretKey;

    fn verifies(token: &str, secrets: &[JwtSecretKey], audience: &str) -> bool {
        crate::middleware::auth::verify_token_with_secrets(
            token,
            secrets,
            crate::middleware::auth::ACCESS_TOKEN_USE,
            audience,
        )
        .is_ok()
    }

    if let Some(container) =
        req.app_data::<actix_web::web::Data<crate::repositories::container::AppContainer>>()
    {
        return verifies(
            token,
            &container.config.jwt_secrets,
            &container.config.jwt_audience,
        );
    }
    if let Some(config) = req.app_data::<actix_web::web::Data<AppConfig>>() {
        return verifies(token, &config.jwt_secrets, &config.jwt_audience);
    }
    false
}

pub struct CsrfProtection {
    exclude_paths: Vec<String>,
    cookie_auth_paths: Vec<String>,
}

impl CsrfProtection {
    /// Create a new CSRF protection middleware.
    ///
    /// - `exclude_paths`: Additional path prefixes to skip CSRF checks
    ///   (unauthenticated endpoints like login, register, webhooks).
    /// - `cookie_auth_paths`: Path prefixes that **always** enforce CSRF,
    ///   even with a Bearer token. Set via `CSRF_COOKIE_AUTH_PATHS` env var.
    ///   Defaults to the admin scope **plus every cookie-authenticated `/auth`
    ///   endpoint** (session, refresh, logout): those carry the httpOnly
    ///   `refresh_token` cookie, so a forged cross-site request must never
    ///   reach them - not even when the SPA also sends a Bearer header, which
    ///   would otherwise suppress the CSRF check.
    pub fn new(exclude_paths: Vec<String>) -> Self {
        let mut defaults = vec![
            "/api/v1/auth/login".to_string(),
            "/api/v1/auth/login/".to_string(),
            "/api/v1/auth/register".to_string(),
            "/api/v1/auth/register/".to_string(),
            "/api/v1/auth/recover".to_string(),
            "/api/v1/auth/recover/".to_string(),
            // The semantic alias of recover: unauthenticated, changes no
            // session state, and the SPA calls it before any CSRF cookie
            // exists (the page is served by the frontend), so it must be
            // excluded exactly like recover itself.
            "/api/v1/auth/forgot-password".to_string(),
            "/api/v1/auth/forgot-password/".to_string(),
            // Same posture as forgot-password: unauthenticated, changes no
            // session state, and the SPA may call it before any CSRF cookie
            // exists (e.g. right after a failed registration email).
            "/api/v1/auth/resend-confirmation".to_string(),
            "/api/v1/auth/resend-confirmation/".to_string(),
            "/api/v1/auth/reset".to_string(),
            "/api/v1/auth/reset/".to_string(),
            "/api/v1/auth/confirm".to_string(),
            "/api/v1/auth/confirm/".to_string(),
            "/api/v1/webhooks".to_string(),
            "/api/v1/webhooks/".to_string(),
        ];

        defaults.extend(exclude_paths);

        // The env var extends the defaults (see merged_cookie_auth_paths).
        let cookie_auth_paths =
            merged_cookie_auth_paths(std::env::var("CSRF_COOKIE_AUTH_PATHS").ok().as_deref());

        Self {
            exclude_paths: defaults,
            cookie_auth_paths,
        }
    }

    /// Override `cookie_auth_paths` directly (for testing or programmatic config).
    pub fn with_cookie_auth_paths(mut self, paths: Vec<String>) -> Self {
        self.cookie_auth_paths = paths;
        self
    }
}

impl<S> Transform<S, ServiceRequest> for CsrfProtection
where
    S: Service<ServiceRequest, Response = ServiceResponse<BoxBody>, Error = ActixError> + 'static,
    S::Future: 'static,
{
    type Response = ServiceResponse<BoxBody>;
    type Error = ActixError;
    type InitError = ();
    type Transform = CsrfProtectionMiddleware<S>;
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ready(Ok(CsrfProtectionMiddleware {
            service: Rc::new(service),
            exclude_paths: self.exclude_paths.clone(),
            cookie_auth_paths: self.cookie_auth_paths.clone(),
        }))
    }
}

pub struct CsrfProtectionMiddleware<S> {
    service: Rc<S>,
    exclude_paths: Vec<String>,
    cookie_auth_paths: Vec<String>,
}

impl<S> Service<ServiceRequest> for CsrfProtectionMiddleware<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<BoxBody>, Error = ActixError> + 'static,
    S::Future: 'static,
{
    type Response = ServiceResponse<BoxBody>;
    type Error = ActixError;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(
        &self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.service.poll_ready(cx)
    }

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let svc = self.service.clone();
        let exclude_paths = self.exclude_paths.clone();
        let cookie_auth_paths = self.cookie_auth_paths.clone();

        Box::pin(async move {
            let should_check = {
                let path = req.uri().path();
                let path_excluded = exclude_paths.iter().any(|p| path.starts_with(p));

                // Paths that use cookie-based auth must always enforce CSRF,
                // even when a Bearer token is present.
                let is_cookie_auth_path = cookie_auth_paths.iter().any(|p| path.starts_with(p));

                // Only a Bearer token whose signature validates earns the
                // skip: an unverified header must never suppress the check.
                let has_verified_bearer = bearer_token_is_verified(&req);

                if is_cookie_auth_path {
                    // Cookie auth paths: always enforce CSRF
                    !path_excluded
                } else {
                    // Standard paths: skip CSRF for verified Bearer requests
                    !path_excluded && !has_verified_bearer
                }
            };

            let is_state_changing = {
                let method = req.method();
                method == Method::POST
                    || method == Method::PUT
                    || method == Method::PATCH
                    || method == Method::DELETE
            };

            if should_check && is_state_changing {
                let header_token = req
                    .headers()
                    .get("csrf-token")
                    .and_then(|h| h.to_str().ok())
                    .map(|s| s.to_string());

                let cookie_token = req.cookie(CSRF_COOKIE_NAME).map(|c| c.value().to_string());

                // Extract CSRF secret key from whichever app_data source is registered.
                // Priority: bare AppConfig (test setups) → AppState (main app) → AppContainer.
                let secret_key = extract_csrf_config_from_request(&req).map(|c| c.csrf_secret_key);

                let is_valid = match (&header_token, &cookie_token, &secret_key) {
                    (Some(header), Some(cookie), Some(key)) => {
                        header == cookie && validate_csrf_token(header, key)
                    },
                    _ => false,
                };

                if !is_valid {
                    let response = HttpResponse::Forbidden()
                        .json(serde_json::json!({
                            "error": {
                                "code": "CSRF_TOKEN_INVALID",
                                "message": t!("middleware.csrf_invalid").into_owned()
                            }
                        }))
                        .map_into_boxed_body();

                    let (req, _) = req.into_parts();
                    return Ok(ServiceResponse::new(req, response));
                }
            }

            let mut res = svc.call(req).await?;

            // Rotate CSRF token on successful state-changing requests.
            // Uses the same three-source lookup so rotation works regardless of
            // which app_data variant is registered.
            if should_check && is_state_changing {
                if let Some(config) = extract_csrf_config_from_response(&res) {
                    let new_token = generate_csrf_token(&config.csrf_secret_key);
                    let cookie = build_csrf_cookie(&config, &new_token);

                    res.response_mut().headers_mut().append(
                        actix_web::http::header::SET_COOKIE,
                        cookie.to_string().parse().unwrap(),
                    );
                } else {
                    tracing::warn!(
                        event = "csrf.config_missing_on_rotation",
                        path = %res.request().uri().path(),
                        "CSRF middleware: AppConfig not found in app_data — \
                         token rotation skipped. Register AppState or AppContainer \
                         in the middleware chain."
                    );
                }
            }

            // Set the CSRF cookie on responses that don't already carry one —
            // including state-changing responses like login/register/refresh.
            // The SPA must hold a valid token before its NEXT state-changing
            // request; in particular the post-login silent refresh
            // (POST /auth/refresh without a Bearer) would 403 if the login
            // POST never set the cookie (no GET is guaranteed in between).
            // Uses the same three-source lookup so the initial cookie is
            // always emitted regardless of which app_data variant is
            // registered.
            if !response_sets_csrf_cookie(&res) {
                if let Some(config) = extract_csrf_config_from_response(&res) {
                    let csrf_token = generate_csrf_token(&config.csrf_secret_key);
                    let cookie = build_csrf_cookie(&config, &csrf_token);

                    res.response_mut().headers_mut().append(
                        actix_web::http::header::SET_COOKIE,
                        cookie.to_string().parse().unwrap(),
                    );
                } else {
                    tracing::warn!(
                        event = "csrf.config_missing_on_get",
                        path = %res.request().uri().path(),
                        "CSRF middleware: AppConfig not found in app_data — \
                         initial CSRF cookie not set. Register AppState or \
                         AppContainer in the middleware chain."
                    );
                }
            }

            Ok(res.map_into_boxed_body())
        })
    }
}

/// Extract a cloned `AppConfig` from a `ServiceRequest`, trying all registered
/// `app_data` sources in priority order:
///
/// 1. Bare `AppConfig` — used in unit tests and lightweight test setups.
/// 2. `Data<AppState>` — the primary source in the running server.
/// 3. `Data<AppContainer>` — fallback; also has access to the full config.
///
/// Returns `None` only when none of the three sources is registered, which
/// should never happen in production but is logged as a warning at call sites.
fn extract_csrf_config_from_request(req: &actix_web::dev::ServiceRequest) -> Option<AppConfig> {
    req.app_data::<AppConfig>()
        .cloned()
        .or_else(|| {
            req.app_data::<actix_web::web::Data<crate::AppState>>()
                .map(|s| (*s.config).clone())
        })
        .or_else(|| {
            req.app_data::<actix_web::web::Data<crate::repositories::container::AppContainer>>()
                .map(|c| (*c.config).clone())
        })
}

/// Same lookup as [`extract_csrf_config_from_request`] but operates on the
/// `ServiceResponse` after the inner service has run (used for cookie emission).
/// Uses `HttpRequest` which is what `ServiceResponse::request()` returns.
fn extract_csrf_config_from_response<B>(
    res: &actix_web::dev::ServiceResponse<B>,
) -> Option<AppConfig> {
    let req = res.request();
    req.app_data::<AppConfig>()
        .cloned()
        .or_else(|| {
            req.app_data::<actix_web::web::Data<crate::AppState>>()
                .map(|s| (*s.config).clone())
        })
        .or_else(|| {
            req.app_data::<actix_web::web::Data<crate::repositories::container::AppContainer>>()
                .map(|c| (*c.config).clone())
        })
}

/// Generate a CSRF token with embedded timestamp: `{timestamp}.{nonce}.{hmac}`
pub fn generate_csrf_token(secret_key: &str) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};

    use hmac::{Hmac, Mac};
    use rand::RngCore;
    use rand::rngs::OsRng;
    use sha2::Sha256;

    type HmacSha256 = Hmac<Sha256>;

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let mut nonce = [0u8; 16];
    OsRng.fill_bytes(&mut nonce);

    let mut mac =
        HmacSha256::new_from_slice(secret_key.as_bytes()).expect("HMAC can take key of any size");

    mac.update(&timestamp.to_be_bytes());
    mac.update(&nonce);

    let result = mac.finalize();
    let sig = hex::encode(result.into_bytes());

    format!("{}.{}.{}", timestamp, hex::encode(nonce), sig)
}

/// Validate a CSRF token: check HMAC integrity and expiry.
/// Also accepts tokens within the grace period after rotation.
fn validate_csrf_token(token: &str, secret_key: &str) -> bool {
    use std::time::{SystemTime, UNIX_EPOCH};

    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    type HmacSha256 = Hmac<Sha256>;

    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return false;
    }

    let timestamp_str = parts[0];
    let nonce_str = parts[1];
    let sig_str = parts[2];

    let timestamp = match timestamp_str.parse::<u64>() {
        Ok(ts) => ts,
        Err(_) => return false,
    };

    let nonce = match hex::decode(nonce_str) {
        Ok(n) => n,
        Err(_) => return false,
    };

    let sig = match hex::decode(sig_str) {
        Ok(s) => s,
        Err(_) => return false,
    };

    if nonce.len() != 16 {
        return false;
    }

    // Recompute HMAC and compare
    let mut mac =
        HmacSha256::new_from_slice(secret_key.as_bytes()).expect("HMAC can take key of any size");
    mac.update(&timestamp.to_be_bytes());
    mac.update(&nonce);

    if mac.verify_slice(&sig).is_err() {
        return false;
    }

    // Check token expiry (with grace period for rotation)
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let max_age = CSRF_TOKEN_EXPIRY_SECS + CSRF_ROTATION_GRACE_SECS;
    now.saturating_sub(timestamp) <= max_age
}

fn build_csrf_cookie(config: &AppConfig, token: &str) -> Cookie<'static> {
    let same_site = match std::env::var("AUTH_COOKIE_SAME_SITE")
        .unwrap_or_else(|_| "strict".to_string()) // Default to Strict for CSRF protection
        .to_ascii_lowercase()
        .as_str()
    {
        "none" if !is_production_like(config) => SameSite::Lax,
        "none" => SameSite::None,
        "strict" => SameSite::Strict,
        "lax" if is_production_like(config) => SameSite::Strict, // Upgrade to Strict in prod
        _ => SameSite::Strict, // Default: Strict in all environments
    };

    let mut cookie = Cookie::build(CSRF_COOKIE_NAME, token.to_owned())
        .http_only(false)
        .path("/")
        .same_site(same_site)
        .max_age(actix_web::cookie::time::Duration::minutes(
            (CSRF_TOKEN_EXPIRY_SECS / 60) as i64,
        ));

    // Use `should_use_secure_cookies()` instead of bare `is_production_like()` so
    // that developers tunnelling through HTTPS proxies (ngrok, Cloudflare Tunnel,
    // etc.) can opt in via COOKIE_SECURE=true without changing the environment name.
    if config.should_use_secure_cookies() {
        cookie = cookie.secure(true);
    }

    cookie.finish()
}

fn is_production_like(config: &AppConfig) -> bool {
    matches!(
        config.environment,
        crate::config::app_config::Environment::Staging
            | crate::config::app_config::Environment::Production
    )
}

/// True when the response already carries a `csrf_token` Set-Cookie
/// (e.g. the rotation branch above just appended one).
fn response_sets_csrf_cookie<B>(res: &actix_web::dev::ServiceResponse<B>) -> bool {
    res.response()
        .headers()
        .get_all(actix_web::http::header::SET_COOKIE)
        .any(|value| {
            value
                .to_str()
                .map(|v| v.starts_with("csrf_token="))
                .unwrap_or(false)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_csrf_token_generation() {
        let token = generate_csrf_token("test-secret");
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);

        let timestamp = parts[0].parse::<u64>().unwrap();
        assert!(timestamp > 0);

        assert_eq!(parts[1].len(), 32); // 16 bytes hex
        assert_eq!(parts[2].len(), 64); // 32 bytes hex (HMAC-SHA256)
    }

    #[test]
    fn test_csrf_token_validate_valid() {
        let token = generate_csrf_token("test-secret");
        assert!(validate_csrf_token(&token, "test-secret"));
    }

    #[test]
    fn test_csrf_token_validate_wrong_secret() {
        let token = generate_csrf_token("test-secret");
        assert!(!validate_csrf_token(&token, "wrong-secret"));
    }

    #[test]
    fn test_csrf_token_validate_tampered() {
        let token = generate_csrf_token("test-secret");
        let mut parts: Vec<&str> = token.split('.').collect();
        // Tamper with the nonce
        parts[1] = "00000000000000000000000000000000";
        let tampered = parts.join(".");
        assert!(!validate_csrf_token(&tampered, "test-secret"));
    }

    #[test]
    fn test_csrf_token_validate_expired() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // Create a token with timestamp that exceeds max age
        let expired_timestamp = now - CSRF_TOKEN_EXPIRY_SECS - CSRF_ROTATION_GRACE_SECS - 100;

        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        type HmacSha256 = Hmac<Sha256>;

        let mut nonce = [0u8; 16];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut nonce);

        let mut mac = HmacSha256::new_from_slice(b"test-secret").unwrap();
        mac.update(&expired_timestamp.to_be_bytes());
        mac.update(&nonce);
        let sig = hex::encode(mac.finalize().into_bytes());

        let token = format!("{}.{}.{}", expired_timestamp, hex::encode(nonce), sig);

        assert!(!validate_csrf_token(&token, "test-secret"));
    }

    #[test]
    fn test_csrf_token_validate_malformed() {
        assert!(!validate_csrf_token("not-a-token", "secret"));
        assert!(!validate_csrf_token("abc.def", "secret"));
        assert!(!validate_csrf_token("abc.def.ghi.jkl", "secret"));
        assert!(!validate_csrf_token("not_a_number.abc.def", "secret"));
    }

    #[test]
    fn test_csrf_token_different_each_call() {
        let t1 = generate_csrf_token("test-secret");
        let t2 = generate_csrf_token("test-secret");
        assert_ne!(t1, t2);
    }

    #[test]
    fn test_csrf_token_grace_period() {
        use std::time::{SystemTime, UNIX_EPOCH};

        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        type HmacSha256 = Hmac<Sha256>;

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // Token that expired just within grace period
        let token_time = now - CSRF_TOKEN_EXPIRY_SECS - 5; // within grace

        let mut nonce = [0u8; 16];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut nonce);

        let mut mac = HmacSha256::new_from_slice(b"test-secret").unwrap();
        mac.update(&token_time.to_be_bytes());
        mac.update(&nonce);
        let sig = hex::encode(mac.finalize().into_bytes());

        let token = format!("{}.{}.{}", token_time, hex::encode(nonce), sig);

        // Should still be valid within grace period
        assert!(validate_csrf_token(&token, "test-secret"));
    }

    #[test]
    fn test_csrf_token_expiry_constants() {
        assert_eq!(CSRF_TOKEN_EXPIRY_SECS, 900); // 15 minutes
        assert_eq!(CSRF_ROTATION_GRACE_SECS, 30); // 30 seconds
    }

    #[test]
    fn test_exclude_paths_include_auth_endpoints() {
        let csrf = CsrfProtection::new(vec![]);
        assert!(csrf.exclude_paths.iter().any(|p| p == "/api/v1/auth/login"));
        assert!(
            csrf.exclude_paths
                .iter()
                .any(|p| p == "/api/v1/auth/register")
        );
        assert!(csrf.exclude_paths.iter().any(|p| p == "/api/v1/webhooks"));

        // Cookie-authenticated endpoints must NOT be excluded — they are
        // exactly the CSRF-relevant surface (no Bearer header to skip with).
        assert!(
            !csrf.exclude_paths.iter().any(|p| p.contains("refresh")),
            "refresh must be CSRF-protected: got {:?}",
            csrf.exclude_paths
        );
        assert!(
            !csrf.exclude_paths.iter().any(|p| p.contains("logout")),
            "logout must be CSRF-protected: got {:?}",
            csrf.exclude_paths
        );
    }

    #[test]
    fn test_additional_exclude_paths() {
        let csrf = CsrfProtection::new(vec!["/api/v1/custom".to_string()]);
        assert!(csrf.exclude_paths.iter().any(|p| p == "/api/v1/custom"));
        // Defaults still present
        assert!(csrf.exclude_paths.iter().any(|p| p == "/api/v1/auth/login"));
    }

    #[test]
    fn test_cookie_auth_paths_builder() {
        let csrf = CsrfProtection::new(vec![]).with_cookie_auth_paths(vec![
            "/api/v1/admin".to_string(),
            "/api/v1/users".to_string(),
        ]);
        assert_eq!(csrf.cookie_auth_paths.len(), 2);
        assert!(
            csrf.cookie_auth_paths
                .contains(&"/api/v1/admin".to_string())
        );
        assert!(
            csrf.cookie_auth_paths
                .contains(&"/api/v1/users".to_string())
        );
    }

    #[test]
    fn test_cookie_auth_paths_defaults_to_admin() {
        let csrf = CsrfProtection::new(vec![]);
        assert!(!csrf.cookie_auth_paths.is_empty());
        assert!(
            csrf.cookie_auth_paths
                .contains(&"/api/v1/admin".to_string())
        );
    }

    #[test]
    fn test_cookie_auth_paths_cover_every_cookie_authenticated_endpoint() {
        // A Bearer header suppresses CSRF validation on ordinary paths, so the
        // cookie-authenticated endpoints must be listed explicitly or the SPA's
        // own refresh/logout POSTs would travel without a token check.
        let csrf = CsrfProtection::new(vec![]);
        for path in [
            "/api/v1/auth/refresh",
            "/api/v1/auth/refresh/",
            "/api/v1/auth/logout",
            "/api/v1/auth/logout/",
            "/api/v1/auth/session",
            "/api/v1/auth/session/",
        ] {
            assert!(
                csrf.cookie_auth_paths.iter().any(|p| p == path),
                "cookie-authenticated path {} must always enforce CSRF, got {:?}",
                path,
                csrf.cookie_auth_paths
            );
        }
    }

    #[test]
    fn test_cookie_auth_paths_still_honours_environment_override() {
        // The override replaces the defaults: an explicit configuration must
        // not be silently merged with paths the operator never asked for.
        let configured = vec!["/api/v1/admin".to_string(), "/api/v1/users".to_string()];
        let csrf = CsrfProtection::new(vec![]).with_cookie_auth_paths(configured.clone());
        assert_eq!(csrf.cookie_auth_paths.len(), 2);
        assert_eq!(csrf.cookie_auth_paths, configured);
    }

    #[test]
    fn env_cookie_auth_paths_extend_the_defaults() {
        let merged = merged_cookie_auth_paths(Some("/api/v1/custom"));
        assert!(
            merged.contains(&"/api/v1/auth/refresh".to_string()),
            "the env override must not drop the default session paths: {merged:?}"
        );
        assert!(
            merged.contains(&"/api/v1/custom".to_string()),
            "the configured path must be added: {merged:?}"
        );
        let defaults_only = merged_cookie_auth_paths(None);
        assert!(defaults_only.contains(&"/api/v1/auth/refresh".to_string()));
        let blank = merged_cookie_auth_paths(Some(""));
        assert_eq!(blank, defaults_only);
    }

    #[test]
    fn test_cookie_auth_paths_override() {
        let csrf = CsrfProtection::new(vec![])
            .with_cookie_auth_paths(vec!["/api/v1/admin".to_string()])
            .with_cookie_auth_paths(vec!["/api/v1/users".to_string()]);
        assert_eq!(csrf.cookie_auth_paths.len(), 1);
        assert!(
            csrf.cookie_auth_paths
                .contains(&"/api/v1/users".to_string())
        );
    }
}
