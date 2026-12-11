use std::rc::Rc;
use std::sync::Arc;

use actix_web::dev::{Service, ServiceRequest, ServiceResponse, Transform, forward_ready};
use actix_web::{Error, HttpMessage};
use futures::future::{LocalBoxFuture, Ready, ready};
use serde_json::json;

use crate::AppState;
use crate::authz::ability::{CurrentAbility, build_ability_from_grants};
use crate::authz::grants::RoleGrant;
use crate::middleware::auth::{
    ACCESS_TOKEN_USE, Claims, JwtVerifyOutcome, verify_token_with_secrets,
};
use crate::repositories::access_token_blacklist::AccessTokenBlacklist;
use crate::repositories::container::AppContainer;

#[derive(Clone)]
pub struct JwtAuthConfig {
    pub public_paths: Vec<String>,
    /// Skip all Redis-backed revocation checks (per-token blacklist and
    /// per-user credential epoch). Intended for test setups without Redis;
    /// production wiring must always attach a token blacklist.
    pub skip_blacklist_check: bool,
    pub token_blacklist: Option<Arc<AccessTokenBlacklist>>,
}

impl JwtAuthConfig {
    pub fn new(public_paths: Vec<String>) -> Self {
        Self {
            public_paths,
            skip_blacklist_check: false,
            token_blacklist: None,
        }
    }

    /// Config whose public paths mirror `bearer_exempt_routes()` — the
    /// single source of truth for routes reachable without a Bearer token.
    pub fn bearer_exempt() -> Self {
        Self::new(
            crate::middleware::auth::bearer_exempt_routes()
                .into_iter()
                .map(|r| r.pattern)
                .collect(),
        )
    }

    pub fn with_token_blacklist(mut self, blacklist: Arc<AccessTokenBlacklist>) -> Self {
        self.token_blacklist = Some(blacklist);
        self
    }

    pub fn skip_blacklist_check(mut self) -> Self {
        self.skip_blacklist_check = true;
        self
    }

    fn is_public_path(&self, path: &str) -> bool {
        self.public_paths.iter().any(|pattern| {
            if pattern.ends_with('*') {
                let prefix = &pattern[..pattern.len() - 1];
                path.starts_with(prefix)
            } else {
                path == pattern || path.starts_with(&format!("{}/", pattern))
            }
        })
    }
}

#[derive(Clone)]
pub struct JwtAuth {
    config: JwtAuthConfig,
}

impl JwtAuth {
    pub fn new(config: JwtAuthConfig) -> Self {
        Self { config }
    }

    pub fn with_defaults() -> Self {
        Self::new(JwtAuthConfig::bearer_exempt())
    }
}

impl<S, B> Transform<S, ServiceRequest> for JwtAuth
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    S::Future: 'static,
    B: 'static,
{
    type Response = ServiceResponse<actix_web::body::EitherBody<B>>;
    type Error = Error;
    type Transform = JwtAuthMiddleware<S>;
    type InitError = ();
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ready(Ok(JwtAuthMiddleware {
            service: Rc::new(service),
            config: self.config.clone(),
        }))
    }
}

pub struct JwtAuthMiddleware<S> {
    service: Rc<S>,
    config: JwtAuthConfig,
}

fn revocation_only_path(path: &str) -> bool {
    matches!(
        path,
        "/api/v1/auth/session"
            | "/api/v1/auth/session/"
            | "/api/v1/auth/refresh"
            | "/api/v1/auth/refresh/"
    )
}

impl<S, B> Service<ServiceRequest> for JwtAuthMiddleware<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    S::Future: 'static,
    B: 'static,
{
    type Response = ServiceResponse<actix_web::body::EitherBody<B>>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    forward_ready!(service);

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let svc = self.service.clone();
        let config = self.config.clone();

        Box::pin(async move {
            let path = req.uri().path().to_string();

            // No OPTIONS short-circuit: the CORS middleware answers real
            // preflights before this one runs, so a bare OPTIONS reaching
            // here is just another method on a protected route and faces the
            // same identity check as any other.
            if config.is_public_path(&path) {
                return svc.call(req).await.map(ServiceResponse::map_into_left_body);
            }

            let token = req
                .headers()
                .get(actix_web::http::header::AUTHORIZATION)
                .and_then(|h| h.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(|t| t.to_string());

            match token {
                None if revocation_only_path(&path) => {
                    svc.call(req).await.map(ServiceResponse::map_into_left_body)
                },
                None => Err(actix_web::error::ErrorUnauthorized(
                    t!("middleware.missing_header").into_owned(),
                )),
                Some(token) => {
                    // The blacklist half of the shared revocation rule is
                    // collected before the signature is verified; the epoch
                    // half needs the claims, so it is collected right after
                    // verification. `decide_revocation` decides from both,
                    // exactly like the WebSocket handshake now does.
                    let blacklist_answer = blacklist_answer_for(
                        config.skip_blacklist_check,
                        config.token_blacklist.as_ref(),
                        &token,
                    )
                    .await;

                    // Optimized JWT secrets lookup:
                    // 1. Single `app_data` lookup for `AppState` (the common case)
                    // 2. Clone `Arc<Vec<JwtSecretKey>>` which is O(1) instead of cloning the Vec
                    // 3. Fallback to `AppContainer` only when `AppState` is unavailable
                    let secrets = req
                        .app_data::<actix_web::web::Data<AppState>>()
                        .map(|s| s.jwt_secrets.clone())
                        .or_else(|| {
                            req.app_data::<actix_web::web::Data<crate::repositories::container::AppContainer>>()
                                .map(|c| {
                                    Arc::new(c.config.jwt_secrets.clone())
                                })
                        })
                        .ok_or_else(|| {
                            tracing::error!(
                                event = "auth.jwt_config_missing",
                                "JWT secret not available: neither AppState nor AppContainer is configured in the middleware chain"
                            );
                            actix_web::error::ErrorInternalServerError(t!("errors.internal").into_owned())
                        })?;

                    // The audience resolves from the same source and in the
                    // same order as the secrets above: a deployment that
                    // registers both must not verify a token minted against
                    // one config with the audience of the other.
                    let audience = req
                        .app_data::<actix_web::web::Data<AppState>>()
                        .map(|s| s.config.jwt_audience.clone())
                        .or_else(|| {
                            req.app_data::<actix_web::web::Data<
                                    crate::repositories::container::AppContainer,
                                >>()
                                .map(|c| c.config.jwt_audience.clone())
                        })
                        .unwrap_or_else(|| {
                            crate::middleware::auth::DEFAULT_TOKEN_AUDIENCE.to_string()
                        });

                    match verify_token_with_secrets(&token, &secrets, ACCESS_TOKEN_USE, &audience) {
                        Ok(result) => {
                            let metrics = req
                                .app_data::<actix_web::web::Data<AppState>>()
                                .map(|s| s.metrics.clone());
                            if let Some(m) = metrics {
                                match result.outcome {
                                    JwtVerifyOutcome::DirectMatch => m.record_jwt_direct_match(),
                                    JwtVerifyOutcome::FallbackMatch => {
                                        m.record_jwt_fallback_match()
                                    },
                                    JwtVerifyOutcome::Rejected => m.record_jwt_rejected(),
                                }
                            }

                            // The one revocation rule, decided from both
                            // answers together.
                            let epoch_answer =
                                match (&config.token_blacklist, config.skip_blacklist_check) {
                                    (Some(blacklist), false) => {
                                        blacklist.credential_epoch(&result.claims.sub).await
                                    },
                                    _ => Ok(None),
                                };
                            let credential_version_answer =
                                match (&config.token_blacklist, config.skip_blacklist_check) {
                                    (Some(blacklist), false) => {
                                        blacklist.credential_version(&result.claims.sub).await
                                    },
                                    _ => Ok(None),
                                };
                            let revocation_answers =
                                crate::middleware::token_revocation::RevocationAnswers {
                                    blacklisted: blacklist_answer,
                                    epoch: epoch_answer,
                                };
                            match crate::middleware::token_revocation::decide_revocation_with_credential_version(
                                &revocation_answers,
                                result.claims.iat,
                                result.claims.credential_version,
                                credential_version_answer,
                            ) {
                                crate::middleware::token_revocation::RevocationOutcome::Revoked => {
                                    tracing::info!(
                                        event = "auth.token_revoked",
                                        user_id = %result.claims.sub,
                                        "Token rejected by the revocation rule"
                                    );
                                    return Err(
                                        actix_web::error::InternalError::from_response(
                                            "token_revoked",
                                            token_revoked_response(),
                                        )
                                        .into(),
                                    );
                                },
                                crate::middleware::token_revocation::RevocationOutcome::Indeterminate => {
                                    if let Some((event, error)) =
                                        revocation_answers.indeterminacy_cause()
                                    {
                                        tracing::error!(
                                            event,
                                            error = %error,
                                            "Revocation status unavailable (Redis); failing closed"
                                        );
                                    }
                                    return Err(
                                        actix_web::error::InternalError::from_response(
                                            "auth_status_unavailable",
                                            auth_status_unavailable_response(),
                                        )
                                        .into(),
                                    );
                                },
                                crate::middleware::token_revocation::RevocationOutcome::Valid => {},
                            }

                            req.extensions_mut().insert(result.claims.clone());

                            let grants = load_grants(&req, &result.claims.sub).await;
                            let ability = build_ability_from_grants(result.claims.sub, &grants);
                            req.extensions_mut().insert(CurrentAbility::new(ability));

                            svc.call(req).await.map(ServiceResponse::map_into_left_body)
                        },
                        Err(_) if revocation_only_path(&path) => {
                            let metrics = req
                                .app_data::<actix_web::web::Data<AppState>>()
                                .map(|s| s.metrics.clone());
                            if let Some(m) = metrics {
                                m.record_jwt_rejected();
                            }
                            // Bearer is optional on session/refresh. Invalid or
                            // expired Bearer does not block independently valid
                            // refresh-cookie authentication; a verified but
                            // revoked Bearer was rejected above.
                            svc.call(req).await.map(ServiceResponse::map_into_left_body)
                        },
                        Err(_) => {
                            let metrics = req
                                .app_data::<actix_web::web::Data<AppState>>()
                                .map(|s| s.metrics.clone());
                            if let Some(m) = metrics {
                                m.record_jwt_rejected();
                            }
                            // One code for every verification failure: an
                            // expired token, a forged one and a token of
                            // another audience all answer the same refusal,
                            // and naming one reason would lie about the
                            // others. The rollout story of the audience
                            // claim lives here: a token minted before the
                            // claim existed fails here, and the client
                            // answers this 401 with the refresh, which mints
                            // a token that names the audience.
                            let response = actix_web::HttpResponse::Unauthorized().json(json!({
                                "error": {
                                    "code": "TOKEN_INVALID",
                                    "message": t!("middleware.invalid_token").into_owned(),
                                }
                            }));
                            Err(actix_web::error::InternalError::from_response(
                                "invalid_token",
                                response,
                            )
                            .into())
                        },
                    }
                },
            }
        })
    }
}

pub fn extract_claims(req: &actix_web::HttpRequest) -> Result<Claims, crate::errors::AppError> {
    req.extensions().get::<Claims>().cloned().ok_or_else(|| {
        crate::errors::AppError::Unauthorized(t!("middleware.not_authenticated").into_owned())
    })
}

/// Loads the grants of the subject from the database.
///
/// A missing container or a database failure yields an empty grant list, so
/// the request is authorized with no permissions at all (fail closed).
async fn load_grants(req: &ServiceRequest, subject: &uuid::Uuid) -> Vec<RoleGrant> {
    let Some(container) = req.app_data::<actix_web::web::Data<AppContainer>>() else {
        tracing::error!(
            event = "authz.grants_load_failed",
            user_id = %subject,
            "Application container unavailable; failing closed"
        );
        return Vec::new();
    };

    match container
        .users
        .get_user_grants(subject, container.config.account_lockout_duration_secs)
        .await
    {
        Ok(rows) => rows.into_iter().map(RoleGrant::from).collect(),
        Err(error) => {
            tracing::error!(
                event = "authz.grants_load_failed",
                error = %error,
                user_id = %subject,
                "Failed to load the grants of the subject; failing closed"
            );
            Vec::new()
        },
    }
}

/// 401 response for tokens rejected by revocation checks (blacklist or
/// credential epoch). The `TOKEN_REVOKED` code tells the frontend to skip
/// its refresh-retry path — the refresh tokens are revoked alongside.
/// The blacklist half of the shared revocation rule.
///
/// A context without the store, or one that skips the checks (test setups
/// without Redis), answers "not blacklisted": the shared rule then treats
/// the token as live, which is what the skip flag always meant.
async fn blacklist_answer_for(
    skip_blacklist_check: bool,
    token_blacklist: Option<
        &std::sync::Arc<crate::repositories::access_token_blacklist::AccessTokenBlacklist>,
    >,
    token: &str,
) -> Result<bool, crate::middleware::token_revocation::RevocationError> {
    if skip_blacklist_check {
        return Ok(false);
    }

    let Some(blacklist) = token_blacklist else {
        return Ok(false);
    };

    let token_hash = crate::repositories::access_token_blacklist::hash_token_for_blacklist(token);
    blacklist.is_blacklisted(&token_hash).await
}

fn token_revoked_response() -> actix_web::HttpResponse {
    actix_web::HttpResponse::Unauthorized().json(json!({
        "error": {
            "code": "TOKEN_REVOKED",
            "message": t!("middleware.token_revoked").into_owned(),
        }
    }))
}

/// 503 response used when revocation status cannot be verified (Redis
/// unavailable). Mirrors the rate limiter's fail-closed shape: the request
/// is neither accepted nor treated as an auth failure the client could
/// "refresh" its way out of.
fn auth_status_unavailable_response() -> actix_web::HttpResponse {
    actix_web::HttpResponse::ServiceUnavailable().json(json!({
        "error": {
            "code": "AUTH_STATUS_UNAVAILABLE",
            "message": t!("middleware.token_status_unavailable").into_owned(),
        }
    }))
}
