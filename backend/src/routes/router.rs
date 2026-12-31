use actix_web::web;
use utoipa::OpenApi;
use utoipa_scalar::{Scalar, Servable};
use utoipa_swagger_ui::SwaggerUi;

use crate::api_docs::ApiDoc;
pub use crate::controllers::{
    audit_logs_controller, auth_controller, health_controller, metrics_controller,
    permissions_controller, profile_controller, roles_controller, upload_controller,
    users_controller, webhooks_controller,
};
use crate::middleware::csrf_protection::CsrfProtection;
use crate::middleware::pix_webhook_verifier::PixWebhookVerifier;
use crate::middleware::require_admin_middleware::RequireAdminDomain;
use crate::middleware::stripe_webhook_verifier::StripeWebhookVerifier;

/// Extra CSRF exemptions for the auth scope, beyond the unauthenticated
/// defaults inside `CsrfProtection`. Requesting a magic link changes no
/// session state (it only sends email), so it stays exempt like
/// forgot-password; **verifying** one creates a session and is deliberately
/// absent: the SPA seeds the CSRF cookie via the session GET and only
/// submits the verify POST from an explicit user confirmation.
const AUTH_CSRF_EXCLUDE_PATHS: &[&str] = &["/api/v1/auth/magic-link", "/api/v1/auth/magic-link/"];

/// Configure API routes with middleware chain.
///
/// # Middleware Order (Critical)
///
/// The middleware stack order is critical and follows this sequence:
///
/// 1. **JwtAuth (JWT Validation)** - Validates JWT tokens for protected routes
///    - Applied to the `/auth` and `/admin` scopes
///    - `/auth`: public paths come from `bearer_exempt_routes()` (credential
///      and cookie-authenticated endpoints); everything else (me,
///      change-password, 2FA) requires a valid Bearer token and passes the
///      Redis-backed revocation checks (blacklist + credential epoch)
///    - `/admin`: no public paths; always Bearer + revocation checks
///    - Loads the grants of the subject, builds the ability and inserts it in
///      the request extensions as `CurrentAbility`
///    - Handler-level `AuthUser` extractor reads the Claims JwtAuth inserts
///    - Handler-level `CurrentAbility` extractor reads the ability JwtAuth
///      inserts
///
/// 2. **RateLimiter** - Enforces rate limits per IP/client
///    - Runs before RequireApiKey at the `/api/v1` scope so API-key guessing
///      is throttled per IP
///    - Uses Redis-backed sliding window algorithm
///    - Different limits for auth vs API endpoints
///
/// 3. **RequireApiKey (API Key Auth)** - Validates API key for service-to-service communication
///    - Exempt paths (webhooks, auth endpoints) skip this middleware
///    - Note: Webhook endpoints need API key AND are in public routes list
///
/// 4. **CsrfProtection (CSRF)** - Validates CSRF tokens for state-changing operations
///    - Applied only to `/auth` and `/admin` scopes
///    - Skips Bearer token requests (allows API-first apps)
///    - Uses signed cookies for CSRF token validation
///
/// 5. **RequireAdminDomain (admin domain gate)** - Opens the `/admin` scope
///    to the subjects holding a class level allow over a resource of the
///    domain
///    - Registered before JwtAuth so it runs after it (reverse order)
///    - The scoped grants (the self scoped customer role) never open it
///
/// # Design Decisions
///
/// - **JwtAuth on `/auth` and `/admin` scopes**: The `AuthUser` extractor
///   only works when a middleware inserts `Claims` into request extensions,
///   so every authenticated handler must sit behind a JwtAuth-wrapped
///   scope. Public/auth endpoints short-circuit before any token work.
///
/// - **CSRF skips Bearer tokens**: Allows API-first applications to use the API
///   without CSRF tokens while still protecting browser-based form submissions.
///
/// - **Rate limiting after auth**: Prevents brute force attacks from consuming
///   rate limit quota before authentication is attempted.
///
/// - **Webhook routes public but verified**: Webhooks are in the public routes
///   list (skip API key) but have their own signature verification middleware
///   (`StripeWebhookVerifier`).
///
/// # Swagger UI access policy
///
/// The Swagger UI (`/swagger-ui/`) and the OpenAPI JSON (`/api-docs/openapi.json`)
/// are always mounted at the application root, outside the authenticated
/// `/api/v1` scope, so they are reachable without the JWT/API-key middleware
/// stack that guards business endpoints.
///
/// - **Development & Test**: The UI and JSON are public. Developers can open
///   `http://localhost:8080/swagger-ui/` directly in a browser.
/// - **Staging & Production**: The UI and JSON are protected by the
///   `RequireApiKey` middleware. Browsers must send a valid `X-API-Key` header
///   (use a browser extension such as ModHeader, or open the JSON via an
///   authenticated `curl` and import it into Swagger Editor/Insomnia/Postman).
///   This prevents leaking internal route documentation, request/response
///   schemas, and auth scheme details to unauthenticated callers in
///   internet-facing environments.
pub fn config(
    cfg: &mut web::ServiceConfig,
    redis_pool: deadpool_redis::Pool,
    metrics: std::sync::Arc<crate::services::metrics_service::MetricsRegistry>,
) {
    // Redis-backed revocation store shared by every JwtAuth scope:
    // per-token blacklist (logout) + per-user credential epoch
    // (password/2FA change). One instance, stateless — safe to share.
    let token_blacklist = std::sync::Arc::new(
        crate::repositories::access_token_blacklist::AccessTokenBlacklist::new(redis_pool.clone()),
    );

    // Resolve environment-aware auth policy for the Swagger UI / OpenAPI docs.
    //
    // `actix_web::web::ServiceConfig` exposes no public accessor for the
    // already-registered `AppContainer`, so we re-read the `ENVIRONMENT`
    // variable here — the same source `AppConfig::from_env` uses — to decide
    // whether the docs mount requires an API key. This keeps the public
    // `config` signature unchanged.
    let require_api_key_for_docs = matches!(
        std::env::var("ENVIRONMENT")
            .unwrap_or_else(|_| "development".to_string())
            .to_ascii_lowercase()
            .as_str(),
        "staging" | "production"
    );

    let openapi = ApiDoc::openapi();

    // Public docs mount (development & test):
    // Serves the Swagger UI assets and the OpenAPI JSON without any auth.
    if !require_api_key_for_docs {
        cfg.service(
            SwaggerUi::new("/swagger-ui/{_:.*}").url("/api-docs/openapi.json", openapi.clone()),
        )
        .service(Scalar::with_url("/scalar", openapi.clone()))
        // Redirect /swagger-ui (no trailing slash) -> /swagger-ui/ so the
        // relative asset paths in the Swagger UI HTML resolve correctly.
        // NormalizePath::MergeOnly does not add missing trailing slashes,
        // so we handle it explicitly to avoid 404 on the index page.
        .route(
            "/swagger-ui",
            web::get().to(|| async {
                actix_web::HttpResponse::MovedPermanently()
                    .append_header(("Location", "/swagger-ui/"))
                    .finish()
            }),
        );
    }

    cfg.service(
        web::scope("/api/v1")
            // API version guard — version negotiation + deprecation headers.
            // Registered first = innermost = executes last (see note below).
            .wrap(crate::middleware::api_version::ApiVersionGuard::new(
                crate::middleware::api_version::ApiVersionConfig::new(),
            ))
            // Middleware order: Actix runs `wrap()`s in REVERSE registration
            // order (last registered = outermost = executes first). Execution:
            // 1. Rate limiting (global, registered last below) - throttles
            //    everything, including API-key guessing, per IP first
            // 2. API Key auth - rejects unauthenticated service calls
            // 3. API version guard (innermost) - version negotiation last
            // These three are mutually independent (no extension data flows
            // between them).
            // NOTE: /metrics is intentionally NOT in this exempt list.
            // The Prometheus metrics endpoint must require a valid API key
            // (X-API-Key or Authorization: ApiKey <key>) to prevent exposing
            // internal counters, latencies, route names, and system resource
            // information to unauthenticated callers.
            .wrap(crate::middleware::api_key_middleware::RequireApiKey::new(
                vec![
                    "/api/v1/webhooks/*",
                    "/api/v1/ws",
                    "/api/v1/auth/login",
                    "/api/v1/auth/login/",
                    "/api/v1/auth/register",
                    "/api/v1/auth/register/",
                    "/api/v1/auth/session",
                    "/api/v1/auth/session/",
                    "/api/v1/auth/refresh",
                    "/api/v1/auth/refresh/",
                    "/api/v1/auth/logout",
                    "/api/v1/auth/logout/",
                    "/api/v1/auth/recover",
                    "/api/v1/auth/recover/",
                    "/api/v1/auth/forgot-password",
                    "/api/v1/auth/forgot-password/",
                    "/api/v1/auth/reset",
                    "/api/v1/auth/reset/",
                    "/api/v1/auth/confirm",
                    "/api/v1/auth/confirm/",
                    "/api/v1/auth/magic-link",
                    "/api/v1/auth/magic-link/",
                    "/api/v1/auth/magic-link/verify",
                    "/api/v1/auth/magic-link/verify/",
                    "/api/v1/health",
                    "/api/v1/health/",
                ],
            ))
            // Rate limiting is registered last (outermost, executes first)
            // so unauthenticated traffic - including API-key guessing - is
            // throttled per IP before any key check runs.
            .wrap(
                crate::middleware::rate_limit_middleware::RateLimiter::new(
                    redis_pool.clone(),
                    crate::middleware::rate_limit_middleware::RATE_API,
                )
                .with_metrics(Some(metrics.clone())),
            )
            // Auth routes - no RBAC needed
            //
            // Middleware nesting (actix: last registered = outermost = runs
            // first): JwtAuth → RateLimiter → CsrfProtection → routes.
            // 1. JwtAuth (outermost) validates the Bearer token and enforces
            //    revocation (blacklist + credential epoch) for
            //    extractor-based handlers (me, change-password, 2FA); public
            //    paths from `bearer_exempt_routes()` short-circuit instantly.
            // 2. CsrfProtection must stay innermost — its Transform requires
            //    BoxBody, so it wraps the routes directly.
            .service(
                web::scope("/auth")
                    .wrap(CsrfProtection::new(
                        AUTH_CSRF_EXCLUDE_PATHS
                            .iter()
                            .map(|path| (*path).to_string())
                            .collect(),
                    ))
                    // Monitors only the Default category: the outer /api/v1
                    // limiter already charges AuthStrict and AuthSession with
                    // the same category-derived keys (single-charge rule).
                    .wrap(
                        crate::middleware::rate_limit_middleware::RateLimiter::default_only(
                            redis_pool.clone(),
                            crate::middleware::rate_limit_middleware::RATE_AUTH,
                        )
                        .with_metrics(Some(metrics.clone())),
                    )
                    .wrap(crate::middleware::auth::JwtAuth::new(
                        crate::middleware::auth_middleware::JwtAuthConfig::bearer_exempt()
                            .with_token_blacklist(token_blacklist.clone()),
                    ))
                    .configure(auth_controller::config),
            )
            // Webhook routes
            .service(
                web::scope("/webhooks/stripe")
                    .wrap(StripeWebhookVerifier::new())
                    .configure(webhooks_controller::stripe_config),
            )
            .service(
                web::scope("/webhooks/pix")
                    .wrap(PixWebhookVerifier::new())
                    .configure(webhooks_controller::pix_config),
            )
            // Self service profile routes (outside the admin domain): the
            // subject only ever touches its own record, so the handlers
            // authorize with an instance check.
            .service(
                web::scope("/api/v1")
                    .wrap(CsrfProtection::new(vec![]))
                    .wrap(crate::middleware::auth::JwtAuth::new(
                        crate::middleware::auth_middleware::JwtAuthConfig::new(vec![])
                            .with_token_blacklist(token_blacklist.clone()),
                    ))
                    .configure(profile_controller::config),
            )
            // Admin domain routes
            // Actix executes `wrap()`s in REVERSE registration order: the LAST
            // registered middleware is the OUTERMOST and runs FIRST on the
            // request (actix-web `App::wrap`: `endpoint: apply(mw, self.endpoint)`).
            // Registration below is therefore bottom-up for execution order.
            // Execution order:
            // 1. JwtAuth (outermost) - validates JWT, loads the grants of the
            //    subject, builds the ability and inserts it in the extensions
            // 2. RequireAdminDomain - opens the admin domain to the subjects
            //    holding a class level allow over a resource of the domain; it
            //    reads the ability, so it MUST run after JwtAuth (i.e. be
            //    registered BEFORE it)
            // 3. CsrfProtection (innermost) - checks CSRF for browser forms.
            //    Its Transform impl requires `BoxBody`, so it must wrap the
            //    routes directly. Order vs auth is irrelevant for security:
            //    cookie-auth paths always enforce CSRF (see CsrfProtection).
            // 4. Admin handlers authorize against the ability of the request
            // WARNING: registering RequireAdminDomain after JwtAuth makes it
            // run BEFORE JwtAuth, so the ability is never present in the
            // request extensions and EVERY admin request fails with 401 - do
            // not reorder without updating the stack-order regression test.
            .service(
                web::scope("/admin")
                    .wrap(CsrfProtection::new(vec![]))
                    .wrap(RequireAdminDomain::new())
                    .wrap(crate::middleware::auth::JwtAuth::new(
                        crate::middleware::auth_middleware::JwtAuthConfig::new(vec![])
                            .with_token_blacklist(token_blacklist.clone()),
                    ))
                    .configure(permissions_controller::config)
                    .configure(roles_controller::config)
                    .configure(users_controller::config)
                    .configure(audit_logs_controller::config)
                    .configure(upload_controller::config),
            )
            .configure(health_controller::config)
            .configure(metrics_controller::config)
            // WebSocket route (inside /api/v1 scope)
            .service(
                web::resource("/ws").route(web::get().to(crate::ws::redis_handler::ws_handler)),
            ),
    );

    // Authenticated docs mount (staging & production):
    // The same Swagger UI + OpenAPI JSON, but inside a scope guarded by the
    // `RequireApiKey` middleware. Browsers/clients must send a valid
    // `X-API-Key` header to load the UI or the spec. In dev/test the public
    // mount above is registered instead and this one is skipped.
    if require_api_key_for_docs {
        cfg.service(
            web::scope("")
                .wrap(
                    crate::middleware::api_key_middleware::RequireApiKey::new(vec![
                        // Everything else under this scope requires the API key,
                        // so we only exempt the health route that the API exposes
                        // for liveness probes (already protected elsewhere).
                        "/health",
                        "/health/",
                        "/api/v1/health",
                        "/api/v1/health/",
                    ])
                    .with_required_scope(crate::models::api_key::ApiKeyScope::Docs),
                )
                .service(
                    SwaggerUi::new("/swagger-ui/{_:.*}")
                        .url("/api-docs/openapi.json", openapi.clone()),
                )
                .service(Scalar::with_url("/scalar", openapi.clone())),
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn magic_link_verify_is_not_csrf_exempt() {
        // Verify creates session state, so it must carry the double-submit
        // CSRF check like refresh/logout; only the token *request* (which
        // sends email and changes no session) stays exempt.
        assert!(
            super::AUTH_CSRF_EXCLUDE_PATHS.contains(&"/api/v1/auth/magic-link"),
            "requesting a magic link stays exempt: {:?}",
            super::AUTH_CSRF_EXCLUDE_PATHS
        );
        assert!(
            !super::AUTH_CSRF_EXCLUDE_PATHS
                .iter()
                .any(|path| path.contains("verify")),
            "verify must not be exempt: {:?}",
            super::AUTH_CSRF_EXCLUDE_PATHS
        );
    }
}
