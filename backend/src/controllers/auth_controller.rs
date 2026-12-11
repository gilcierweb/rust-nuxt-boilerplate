use actix_web::cookie::time::Duration;
use actix_web::cookie::{Cookie, SameSite};
use actix_web::{HttpRequest, HttpResponse, get, post, web};
use diesel::result::Error as DieselError;
use serde::{Deserialize, Serialize};
use time::{Duration as TimeDuration, OffsetDateTime};
use utoipa::ToSchema;
use uuid::Uuid;
use validator::Validate;

use crate::authz::ability::{CurrentAbility, build_ability_from_grants};
use crate::authz::default_role::resolve_default_registration_role;
use crate::authz::effective_role::effective_role;
use crate::authz::grants::RoleGrant;
use crate::config::AppConfig;
use crate::errors::{AppError, AppResult};
use crate::middleware::auth::{AuthUser, create_token_with_kid_and_credential_version};
use crate::models::magic_link_token::NewMagicLinkToken;
use crate::models::profile::NewProfile;
use crate::models::refresh_token::{NewRefreshToken, RefreshToken};
use crate::models::user::{NewUser, User};
use crate::repositories::container::AppContainer;
use crate::repositories::refresh_tokens_repository::RotationOutcome;
use crate::security::SecurityService;
use crate::security::otp_encryption::OtpEncryption;
use crate::services::auth_service::{
    dummy_password_hash, hash_password, needs_rehash, rehash_password, validate_password_strength,
    verify_password,
};
use crate::services::token_service::{generate_random_token, hash_token};
use crate::utils::ip::extract_client_ip;
use crate::utils::validation::first_validation_error_message;

// -- Request/Response DTOs

#[derive(Debug, Deserialize, Validate, ToSchema)]
pub struct RegisterRequest {
    // RFC 5321 §4.5.3 limits the full forward-path to 256 chars; 254 is the
    // practical max for the email address itself.
    #[validate(
        email(message = "auth.validation.invalid_email"),
        length(max = 254, message = "auth.validation.email_too_long")
    )]
    pub email: String,
    // min=12: fast-fail for obviously short inputs before the full strength
    // check. max=128: prevents multi-MB strings from reaching Argon2id.
    #[validate(length(
        min = 12,
        max = 128,
        message = "auth.validation.password_invalid_length"
    ))]
    pub password: String,
    // password_confirmation is compared in the handler; cap at same max to
    // avoid asymmetric allocation.
    #[validate(length(max = 128, message = "auth.validation.password_invalid_length"))]
    pub password_confirmation: String,
    // Optional human-verification token (Cloudflare Turnstile / reCAPTCHA).
    // Enforced only when the deployment opts into `CAPTCHA_PROVIDER`; absent
    // from responses otherwise, so the boilerplate ships with zero
    // third-party verification dependencies.
    #[validate(length(max = 4096, message = "auth.validation.token_invalid"))]
    pub captcha_token: Option<String>,
}

#[derive(Debug, Deserialize, Validate, ToSchema)]
pub struct LoginRequest {
    #[validate(
        email(message = "auth.validation.invalid_email"),
        length(max = 254, message = "auth.validation.email_too_long")
    )]
    pub email: String,
    // No min check here — wrong passwords should still hit the DB lookup so
    // timing is consistent. max=128 prevents large payloads reaching Argon2id.
    #[validate(length(max = 128, message = "auth.validation.password_invalid_length"))]
    pub password: String,
    /// Optional TOTP code if 2FA is enabled (exactly 6 decimal digits)
    #[validate(length(min = 6, max = 6, message = "auth.validation.otp_invalid"))]
    pub otp_code: Option<String>,
    /// Optional backup code if 2FA is enabled (alphanumeric, 8 chars)
    #[validate(length(min = 8, max = 8, message = "auth.validation.backup_code_invalid"))]
    pub backup_code: Option<String>,
}

#[derive(Debug, Deserialize, Validate, ToSchema)]
pub struct RecoverRequest {
    #[validate(
        email(message = "auth.validation.invalid_email"),
        length(max = 254, message = "auth.validation.email_too_long")
    )]
    pub email: String,
}

#[derive(Debug, Deserialize, Validate, ToSchema)]
pub struct ResetPasswordRequest {
    // Reset tokens are random hex strings; cap to avoid unbounded allocations.
    #[validate(length(min = 1, max = 512, message = "auth.validation.token_invalid"))]
    pub token: String,
    // min=12: fast-fail. max=128: prevents large payloads reaching Argon2id.
    #[validate(length(
        min = 12,
        max = 128,
        message = "auth.validation.password_invalid_length"
    ))]
    pub password: String,
    #[validate(length(max = 128, message = "auth.validation.password_invalid_length"))]
    pub password_confirmation: String,
}

#[derive(Debug, Deserialize, Validate, ToSchema)]
pub struct Enable2FARequest {
    /// TOTP codes are exactly 6 decimal digits.
    #[validate(length(min = 6, max = 6, message = "auth.validation.otp_invalid"))]
    pub otp_code: String,
}

#[derive(Debug, Deserialize, Validate, ToSchema)]
pub struct Setup2FARequest {
    /// Optional TOTP code for step-up verification when 2FA is already enabled.
    /// Required if 2FA is currently enabled to prevent unauthorized secret rotation.
    #[validate(length(min = 6, max = 6, message = "auth.validation.otp_invalid"))]
    pub otp_code: Option<String>,
}

#[derive(Debug, Deserialize, Validate, ToSchema)]
pub struct ChangePasswordRequest {
    // Current password: cap at 128 to prevent large payloads reaching Argon2id.
    // No min check — wrong passwords should still reach the verify step so
    // timing stays consistent.
    #[validate(length(max = 128, message = "auth.validation.password_invalid_length"))]
    pub current_password: String,
    // Align min with the password strength policy (12 chars) and cap at 128.
    #[validate(length(
        min = 12,
        max = 128,
        message = "auth.validation.password_invalid_length"
    ))]
    pub new_password: String,
    #[validate(length(max = 128, message = "auth.validation.password_invalid_length"))]
    pub password_confirmation: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AuthResponse {
    pub access_token: String,
    pub token_type: &'static str,
    pub expires_in: i64,
    pub user: UserInfo,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SessionResponse {
    pub access_token: String,
    pub token_type: &'static str,
    pub expires_in: i64,
    pub user: UserInfo,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct UserInfo {
    pub id: Uuid,
    pub email: String,
    pub profile_id: Uuid,
    pub is_otp_enabled: bool,
    pub roles: Vec<String>,
    /// The effective class level `resource:action` authorities, derived from
    /// the database grants. Mirrors `/auth/me` so the frontend can gate its
    /// affordances immediately after login/session without an extra round trip.
    pub permissions: Vec<String>,
}

/// The payload of `/auth/me`: the capabilities the frontend reads, all derived
/// from the grants of the database rather than from the token.
#[derive(Debug, Serialize, ToSchema)]
pub struct MeResponse {
    pub id: Uuid,
    pub email: String,
    /// The names of the roles assigned to the subject.
    pub roles: Vec<String>,
    /// The effective class level `resource:action` authorities.
    pub permissions: Vec<String>,
    /// The presentation role (1 admin, 2 operator, 3 viewer).
    pub role: i32,
}

// POST /api/v1/auth/register
/// Register a new user account.
///
/// Creates the user, the linked profile, and dispatches a confirmation email.
/// The endpoint is intentionally uniform: it always returns `201` with the
/// same shape for valid input, including when the email already exists, so
/// the response cannot enumerate registered addresses.
#[utoipa::path(
    post,
    path = "/api/v1/auth/register",
    tag = "auth",
    request_body = RegisterRequest,
    responses(
        (status = 201, description = "User registered successfully"),
        (status = 400, description = "Validation error"),
        (status = 422, description = "Captcha missing or invalid"),
        (status = 429, description = "Too many requests"),
        (status = 503, description = "Captcha verification service unreachable (fail closed)")
    )
)]
#[post("/register")]
pub async fn register(
    req: HttpRequest,
    container: web::Data<AppContainer>,
    body: web::Json<RegisterRequest>,
) -> AppResult<HttpResponse> {
    body.validate()
        .map_err(|e| AppError::Validation(first_validation_error_message(&e)))?;

    // Get locale from request for localized emails/errors
    let locale = crate::middleware::locale::RequestLocale::from_request(&req);

    // CAPTCHA enforcement first: reject bots for the cost of one validation
    // pass, never for the cost of an Argon2id hash. Disabled deployments
    // (boilerplate default) skip this entirely.
    if container.config.captcha_enabled() {
        use crate::security::captcha::{CaptchaDecision, decide_captcha};
        let decision = decide_captcha(
            container.config.captcha_provider,
            container.config.captcha_verify_url.as_deref(),
            container.config.captcha_secret.as_deref(),
            body.captcha_token.as_deref(),
        )
        .await;

        match decision {
            CaptchaDecision::Verified => {},
            CaptchaDecision::Required => {
                return Err(AppError::Validation(
                    t!("auth.validation.captcha_required", locale = locale).into_owned(),
                ));
            },
            CaptchaDecision::Rejected => {
                return Err(AppError::Validation(
                    t!("auth.validation.captcha_invalid", locale = locale).into_owned(),
                ));
            },
            CaptchaDecision::ServiceUnavailable => {
                // Fail closed: an unreachable verifier must not lose strength
                // the deployment explicitly paid for by enabling it.
                tracing::warn!(
                    event = "auth.register.captcha_unavailable",
                    "captcha siteverify unreachable — failing closed"
                );
                return Err(AppError::ServiceUnavailable(
                    t!("errors.service_unavailable", locale = locale).into_owned(),
                ));
            },
        }
    }

    // Optional email sanity checks. Both are opt-in policies (see AppConfig):
    // the disposable-mail denylist and the mail-exchanger check. They run
    // before the Argon2id hash, so a rejected address costs nothing.
    if let Some(domain) = crate::services::email_validation::email_domain(&body.email) {
        if container.config.disposable_email_blocking
            && crate::services::email_validation::is_disposable_domain(
                &domain,
                &container.config.extra_disposable_domains,
            )
        {
            tracing::warn!(
                event = "auth.register.disposable_email",
                domain = %domain,
                "register blocked: disposable email provider"
            );
            return Err(AppError::Validation(
                t!("auth.validation.disposable_email", locale = locale).into_owned(),
            ));
        }

        if container.config.email_mx_check_enabled
            && let Some(resolver_url) = container.config.email_dns_resolver_url.as_deref()
        {
            match crate::services::email_validation::has_mail_exchanger_with_url(
                &domain,
                resolver_url,
            )
            .await
            {
                Some(false) => {
                    tracing::warn!(
                        event = "auth.register.no_mail_exchanger",
                        domain = %domain,
                        "register blocked: domain publishes no MX records"
                    );
                    return Err(AppError::Validation(
                        t!("auth.validation.email_no_mailbox", locale = locale).into_owned(),
                    ));
                },
                Some(true) => {},
                None => {
                    // Fail open on resolver trouble: the check is advisory and
                    // the rate-limit stack still bounds the abuse.
                    tracing::warn!(
                        event = "auth.register.mx_lookup_unavailable",
                        domain = %domain,
                        "mail exchanger lookup failed — continuing"
                    );
                },
            }
        }
    }

    if body.password != body.password_confirmation {
        return Err(AppError::Validation(
            t!("auth.password.mismatch", locale = locale).into_owned(),
        ));
    }

    validate_password_strength(&body.password, &locale)?;
    let encrypted_password = hash_password(&body.password, container.config.as_ref())?;
    let now = OffsetDateTime::now_utc();
    let confirmation_token = Uuid::new_v4().to_string();
    let confirmation_token_digest = hash_token(
        &confirmation_token,
        &container.config.refresh_token_hash_salt,
    );
    let security = SecurityService::from_config(container.config.as_ref())?;
    let protected_email = security.protect_email(&body.email)?;
    let email_fingerprint = fingerprint_value(&protected_email.blind_index);

    let new_user = NewUser {
        id: Uuid::new_v4(),
        email_blind_index: protected_email.blind_index,
        email_encrypted: protected_email.encrypted,
        encrypted_password,
        confirmation_token_digest: Some(confirmation_token_digest),
        confirmation_sent_at: Some(now),
        unconfirmed_email_blind_index: None,
        unconfirmed_email_encrypted: None,
        encryption_key_version: protected_email.key_version,
        created_at: now,
        updated_at: now,
    };

    // Resolve the role of the new account before writing anything: a missing
    // or ambiguous role refuses the registration (fail closed), so an account
    // never lands without a role.
    let default_role_id = match resolve_default_registration_role(
        &container
            .users
            .find_assignable_roles_by_name(&container.config.register_default_role)
            .await
            .map_err(AppError::Database)?,
    ) {
        Ok(role_id) => role_id,
        Err(error) => {
            tracing::error!(
                event = "auth.register.default_role_unusable",
                role_name = %container.config.register_default_role,
                error = ?error,
                "the default registration role is missing or ambiguous"
            );
            return Err(AppError::Internal(t!("errors.internal").into_owned()));
        },
    };

    // The user, its profile and its role land in one transaction: a
    // registration never leaves a user without a profile, nor a profile
    // without a role.
    let new_profile = NewProfile::for_user(new_user.id, protected_email.key_version);
    let user: User = match container
        .users
        .create_account(&new_user, &new_profile, default_role_id)
        .await
    {
        Ok(user) => user,
        Err(DieselError::DatabaseError(diesel::result::DatabaseErrorKind::UniqueViolation, _)) => {
            tracing::warn!(
                event = "auth.register.duplicate_email",
                email_fingerprint = %email_fingerprint,
                "register blocked by duplicate email"
            );
            // Anti-enumeration: answer exactly like a successful
            // registration (same status, same shape) so the response
            // cannot probe which addresses are registered. The fresh
            // user_id is decoration; no row owns it.
            return Ok(HttpResponse::Created().json(serde_json::json!({
                "message": t!("auth.register.success"),
                "user_id": Uuid::new_v4(),
            })));
        },
        Err(error) => return Err(AppError::Database(error)),
    };

    let email_service = container.email_service.clone();
    // Get locale from request for localized emails
    let locale = crate::middleware::locale::RequestLocale::from_request(&req);

    // Dispatch the confirmation email outside the request path: a slow mail
    // relay must not hold the Actix worker, and the response must not wait for
    // the SMTP round trip. Failures are logged inside the task.
    let recipient = body.email.clone();
    let email_token = confirmation_token.clone();
    let email_locale = locale.clone();
    crate::utils::background::spawn_background(async move {
        if let Err(error) = email_service
            .send_confirmation_email(&recipient, &email_token, &email_locale)
            .await
        {
            tracing::warn!("confirmation email delivery skipped or failed: {}", error);
        }
    });

    tracing::info!(
        event = "auth.register.success",
        user_id = %user.id,
        email_fingerprint = %email_fingerprint,
        "user registered"
    );

    // Audit trail: a registration is the entry point of an abuse campaign, so
    // the event must be reviewable even when the address is never confirmed.
    // Best effort — a failing audit insert must not undo the registration.
    let audit_entry = build_registration_audit_entry(
        user.id,
        extract_client_ip(&req, &container.config.trusted_proxies),
        req.headers()
            .get("user-agent")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
        &email_fingerprint,
    );
    if let Err(error) = container.domain_audit_logs.create(&audit_entry).await {
        tracing::warn!(
            event = "auth.register.audit_log_failed",
            user_id = %user.id,
            error = %error,
            "failed to record the registration audit entry"
        );
    }

    Ok(HttpResponse::Created().json(serde_json::json!({
        "message": t!("auth.register.success"),
        "user_id": user.id,
    })))
}

// GET /api/v1/auth/confirm?token=xxx
/// Confirm a user email using the token sent during registration.
///
/// The token is opaque to the client; it is stored hashed server-side.
#[utoipa::path(
    get,
    path = "/api/v1/auth/confirm",
    tag = "auth",
    params(
        ("token" = String, Query, description = "Confirmation token delivered by email")
    ),
    responses(
        (status = 200, description = "Email confirmed"),
        (status = 400, description = "Invalid or missing token")
    )
)]
#[get("/confirm")]
pub async fn confirm(
    container: web::Data<AppContainer>,
    query: web::Query<std::collections::HashMap<String, String>>,
) -> AppResult<HttpResponse> {
    let token = query
        .get("token")
        .ok_or_else(|| AppError::BadRequest(t!("auth.reset.token_invalid").into_owned()))?;

    // Find user by confirmation token and confirm email
    let confirmed_user_id = container
        .users
        .confirm_email(&hash_token(
            token,
            &container.config.refresh_token_hash_salt,
        ))
        .await
        .map_err(AppError::Database)?;

    let Some((user_id, identifier_changed)) = confirmed_user_id else {
        tracing::warn!(
            event = "auth.confirm.invalid_token",
            "email confirmation failed"
        );
        return Err(AppError::BadRequest(
            t!("auth.reset.token_invalid").into_owned(),
        ));
    };

    // Registration confirmation does not need revocation. If a pending
    // identifier/email change is being confirmed, invalidate every session
    // established for the previous identity source.
    if identifier_changed {
        revoke_all_user_sessions(container.as_ref(), &user_id).await?;
    }

    tracing::info!(event = "auth.confirm.success", "email confirmed");

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "message": t!("auth.register.email_confirmed")
    })))
}

/// Get user roles with Redis caching to avoid N+1 queries
/// Cache TTL: 10 minutes (roles are low-churn; invalidation is explicit via
/// `invalidate_user_roles_cache` and `invalidate_role_cache` on role changes)
async fn get_cached_user_roles(container: &AppContainer, user_id: &Uuid) -> AppResult<Vec<String>> {
    const ROLE_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(600);

    let cache_key = format!("user_roles:{}", user_id);

    // Try to get from cache first
    if let Some(cached_roles) = container.cache.get::<Vec<String>>(&cache_key).await {
        return Ok(cached_roles);
    }

    // Cache miss - fetch from database
    let roles = container
        .users
        .get_user_roles(user_id)
        .await
        .map_err(AppError::Database)?;

    // Cache for 10 minutes (explicit invalidation on role changes)
    let _ = container
        .cache
        .set_with_ttl(&cache_key, &roles, ROLE_CACHE_TTL)
        .await;

    Ok(roles)
}

/// Loads the grants of the user and builds the ability they describe.
///
/// The ability is the only source of truth for the role carried by the
/// issued token, so the role always mirrors the effective permissions.
async fn user_ability(container: &AppContainer, user_id: Uuid) -> AppResult<CurrentAbility> {
    let rows = container
        .users
        .get_user_grants(&user_id, container.config.account_lockout_duration_secs)
        .await
        .map_err(AppError::Database)?;
    let grants: Vec<RoleGrant> = rows.into_iter().map(RoleGrant::from).collect();

    Ok(CurrentAbility::new(build_ability_from_grants(
        user_id, &grants,
    )))
}

/// Invalidate cached user roles (call when roles change for a specific user)
pub async fn invalidate_user_roles_cache(container: &AppContainer, user_id: &Uuid) {
    let cache_key = format!("user_roles:{}", user_id);
    let _ = container.cache.delete(&cache_key).await;
}

/// Invalidate role cache for all users assigned to a given role.
///
/// Called from role CRUD endpoints (create, update, delete) to ensure
/// stale role data does not persist beyond the 10-minute TTL window.
pub async fn invalidate_role_cache(container: &AppContainer, role_id: &Uuid) {
    if let Ok(user_roles) = container.user_roles.find_by_role(role_id).await {
        for ur in user_roles {
            invalidate_user_roles_cache(container, &ur.user_id).await;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecondFactorCheck {
    NotRequired,
    Required,
    Verified,
}

/// Record one failed authentication proof (password, TOTP or backup code)
/// against the account lockout budget. When the failure engages the lock,
/// every existing session is revoked at once: access tokens through the
/// credential bump, refresh tokens in the database.
/// Failed password attempts from one IP against one account before that IP
/// is turned away locally with 429, without counting toward the account
/// lockout: a single attacking IP must not be able to lock the victim out
/// (distributed guessing is still bounded by the global lockout counter
/// and the AuthStrict subnet limiter).
const IP_LOGIN_FAILURE_LIMIT: i64 = 5;

/// Window a per-IP login-failure counter lives in.
const IP_LOGIN_FAILURE_WINDOW_SECS: u64 = 15 * 60;

fn ip_login_failure_key(ip: std::net::IpAddr, user_id: &Uuid) -> String {
    format!("login_fail_ip:{ip}:{user_id}")
}

async fn ip_login_failure_count(container: &AppContainer, key: &str) -> i64 {
    container.cache.get::<i64>(key).await.unwrap_or(0)
}

async fn record_ip_login_failure(container: &AppContainer, key: &str) -> i64 {
    match container.cache.increment(key, 1).await {
        Ok(count) => {
            if count == 1 {
                let _ = container
                    .cache
                    .set_with_ttl(
                        key,
                        &count,
                        std::time::Duration::from_secs(IP_LOGIN_FAILURE_WINDOW_SECS),
                    )
                    .await;
            }
            count
        },
        Err(err) => {
            tracing::warn!(
                event = "auth.login.ip_failure_counter_unavailable",
                error = %err,
                "per-IP login failure counter unavailable; counting only toward the account lockout"
            );
            0
        },
    }
}

async fn record_failed_auth_attempt(container: &AppContainer, user_id: &Uuid) -> AppResult<()> {
    container
        .users
        .record_failed_login(user_id, 10, &container.config.refresh_token_hash_salt)
        .await
        .map_err(AppError::Database)?;

    let user = container
        .users
        .find(user_id)
        .await
        .map_err(AppError::Database)?;
    if user.is_locked(container.config.account_lockout_duration_secs) {
        revoke_all_user_sessions(container, user_id).await?;
    }

    Ok(())
}

async fn verify_second_factor(
    container: &AppContainer,
    user: &User,
    otp_code: Option<&str>,
    backup_code: Option<&str>,
    request_ip: Option<String>,
    user_agent: Option<&str>,
) -> AppResult<SecondFactorCheck> {
    if !user.is_otp_enabled() {
        return Ok(SecondFactorCheck::NotRequired);
    }

    let ip = request_ip.as_deref().unwrap_or("unknown");
    let agent = user_agent.unwrap_or("unknown");

    if let Some(backup_code) = backup_code {
        let backup_codes = user
            .otp_backup_codes
            .as_ref()
            .ok_or_else(|| AppError::Internal(t!("auth.2fa.invalid_backup_codes").into_owned()))?;

        let mut backup_code_valid = false;
        let mut used_index: Option<usize> = None;

        for (index, stored_code_opt) in backup_codes.iter().enumerate() {
            if let Some(stored_code) = stored_code_opt
                && verify_password(backup_code, stored_code)?
            {
                backup_code_valid = true;
                used_index = Some(index);
                break;
            }
        }

        if !backup_code_valid {
            record_failed_auth_attempt(container, &user.id).await?;
            tracing::warn!(
                event = "auth.login.invalid_backup_code",
                user_id = %user.id,
                ip = ip,
                user_agent = agent,
                "login failed: invalid backup code"
            );
            return Err(AppError::Unauthorized(t!("auth.login.failed").into_owned()));
        }

        if let Some(index) = used_index {
            let mut updated_codes = backup_codes.clone();
            updated_codes[index] = None;
            // Atomic consume: if a concurrent verification already took
            // this code, the snapshot no longer matches and this attempt
            // loses — count it as a failed proof instead of a second use.
            let consumed = container
                .users
                .consume_backup_code(&user.id, backup_codes, &updated_codes)
                .await
                .map_err(AppError::Database)?;
            if consumed == 0 {
                record_failed_auth_attempt(container, &user.id).await?;
                tracing::warn!(
                    event = "auth.login.backup_code_already_consumed",
                    user_id = %user.id,
                    ip = ip,
                    user_agent = agent,
                    "login failed: backup code consumed concurrently"
                );
                return Err(AppError::Unauthorized(t!("auth.login.failed").into_owned()));
            }
        }
    } else {
        match otp_code {
            None => return Ok(SecondFactorCheck::Required),
            Some(code) => {
                let stored_secret = user.otp_secret.as_ref().ok_or(AppError::Internal(
                    t!("auth.2fa.invalid_secret").into_owned(),
                ))?;
                let secret = decrypt_otp_secret(
                    container.config.as_ref(),
                    &user.id,
                    stored_secret,
                    user.otp_key_version,
                )?;
                if let Err(error) = verify_totp_and_claim(container, &user.id, &secret, code).await
                {
                    record_failed_auth_attempt(container, &user.id).await?;
                    tracing::warn!(
                        event = "auth.login.invalid_otp",
                        user_id = %user.id,
                        ip = ip,
                        user_agent = agent,
                        "login failed: invalid otp"
                    );
                    return Err(error);
                }
            },
        }
    }

    Ok(SecondFactorCheck::Verified)
}

// POST /api/v1/auth/login
/// Authenticate an existing user and issue an access token.
///
/// When 2FA is enabled, the caller must also supply `otp_code`; otherwise the
/// request is rejected with `403 Forbidden`. Repeated failures may trigger a
/// temporary account lockout (`423 Locked`).
#[utoipa::path(
    post,
    path = "/api/v1/auth/login",
    tag = "auth",
    request_body = LoginRequest,
    responses(
        (status = 200, description = "Login successful", body = AuthResponse),
        (status = 400, description = "Validation error"),
        (status = 401, description = "Unauthorized - Invalid credentials"),
        (status = 403, description = "Forbidden - OTP required"),
        (status = 423, description = "Locked - Temporary lockout due to failed attempts"),
        (status = 429, description = "Too many requests")
    )
)]
#[post("/login")]
pub async fn login(
    req: HttpRequest,
    container: web::Data<AppContainer>,
    body: web::Json<LoginRequest>,
) -> AppResult<HttpResponse> {
    body.validate()
        .map_err(|e| AppError::Validation(first_validation_error_message(&e)))?;

    let security = SecurityService::from_config(container.config.as_ref())?;
    let normalized_email = security.normalize_email(&body.email);
    let email_lookup = security.protect_email(&normalized_email)?;
    let request_ip = extract_client_ip(&req, &container.config.trusted_proxies);
    let user_agent = request_user_agent(&req);

    // Find user by email
    let user: User = match container
        .users
        .find_by_email(&email_lookup.blind_index)
        .await
    {
        Ok(Some(u)) => u,
        Ok(None) => {
            // The fingerprint of the blind index is enough to correlate a
            // retry across log lines. The total user count used to be logged
            // here too: a row count on every unknown-address attempt is both an
            // enumeration aid and a needless full-table count per failure.
            let key_version = container.config.current_encryption_key_version;
            let key_fingerprint = fingerprint_value(container.config.blind_index_key.as_bytes());
            tracing::warn!(
                event = "auth.login.user_not_found",
                email_fingerprint = %fingerprint_value(&email_lookup.blind_index),
                key_fingerprint = %key_fingerprint,
                key_version = key_version,
                ip = request_ip.map(|ip| ip.to_string()).as_deref().unwrap_or("unknown"),
                user_agent = user_agent.as_deref().unwrap_or("unknown"),
                "login failed: user not found"
            );

            // Burn the same Argon2id work the known-account path performs, so a
            // faster response cannot be used to enumerate registered addresses.
            let _ = verify_password(
                &body.password,
                &dummy_password_hash(container.config.as_ref()),
            );

            return Err(AppError::Unauthorized(t!("auth.login.failed").into_owned()));
        },
        Err(e) => return Err(AppError::Database(e)),
    };

    // Check account state (locked / unconfirmed).
    //
    // Returns the GENERIC invalid-credentials error — the same one used
    // for unknown users and wrong passwords — so probing cannot reveal
    // account state. The granular event is only visible in server logs.
    if let Some(reason) = session_block_reason(&user, container.config.as_ref()) {
        // Burn the same Argon2id work the unknown-user and wrong-password
        // paths perform: answering faster here would let timing alone
        // distinguish locked/unconfirmed accounts from the others.
        let _ = verify_password(
            &body.password,
            &dummy_password_hash(container.config.as_ref()),
        );
        let event_name = match reason {
            SessionBlockReason::Locked => "auth.login.blocked_locked",
            SessionBlockReason::Unconfirmed => "auth.login.blocked_unconfirmed",
        };
        tracing::warn!(
            event = event_name,
            user_id = %user.id,
            ip = request_ip.map(|ip| ip.to_string()).as_deref().unwrap_or("unknown"),
            user_agent = user_agent.as_deref().unwrap_or("unknown"),
            "login blocked: invalid account state"
        );
        return Err(AppError::Unauthorized(t!("auth.login.failed").into_owned()));
    }

    // Per-IP failure budget: once this IP has spent it against this
    // account, attempts are turned away before any password work and
    // never reach the account lockout counter, so one IP cannot lock
    // the victim out by itself.
    let ip_failure_key = request_ip.map(|ip| ip_login_failure_key(ip, &user.id));
    let ip_budget_spent = match &ip_failure_key {
        Some(key) => {
            ip_login_failure_count(container.as_ref(), key).await >= IP_LOGIN_FAILURE_LIMIT
        },
        None => false,
    };
    if ip_budget_spent {
        tracing::warn!(
            event = "auth.login.ip_failure_budget_spent",
            user_id = %user.id,
            ip = request_ip.map(|ip| ip.to_string()).as_deref().unwrap_or("unknown"),
            user_agent = user_agent.as_deref().unwrap_or("unknown"),
            "login turned away: per-IP failure budget spent"
        );
        return Err(AppError::TooManyRequests(
            t!("errors.too_many_requests").into_owned(),
        ));
    }

    // Verify password
    let password_valid = verify_password(&body.password, &user.encrypted_password)?;
    if !password_valid {
        // Count the failure against this IP first; only failures inside
        // the per-IP budget reach the account lockout counter.
        let ip_count = match &ip_failure_key {
            Some(key) => record_ip_login_failure(container.as_ref(), key).await,
            None => 0,
        };
        if ip_count < IP_LOGIN_FAILURE_LIMIT {
            record_failed_auth_attempt(container.as_ref(), &user.id).await?;
        }
        tracing::warn!(
            event = "auth.login.invalid_password",
            user_id = %user.id,
            ip = request_ip.map(|ip| ip.to_string()).as_deref().unwrap_or("unknown"),
            user_agent = user_agent.as_deref().unwrap_or("unknown"),
            "login failed: invalid password"
        );
        return Err(AppError::Unauthorized(t!("auth.login.failed").into_owned()));
    }

    // The password proved out: this IP's failure budget resets.
    if let Some(key) = &ip_failure_key {
        let _ = container.cache.delete(key).await;
    }

    let second_factor = verify_second_factor(
        container.as_ref(),
        &user,
        body.otp_code.as_deref(),
        body.backup_code.as_deref(),
        request_ip.map(|ip| ip.to_string()),
        user_agent.as_deref(),
    )
    .await?;

    if second_factor == SecondFactorCheck::Required {
        tracing::info!(
            event = "auth.login.otp_required",
            user_id = %user.id,
            ip = request_ip.map(|ip| ip.to_string()).as_deref().unwrap_or("unknown"),
            "login requires otp"
        );
        return Ok(HttpResponse::Ok().json(serde_json::json!({
            "requires_otp": true,
            "message": t!("auth.2fa.setup_required")
        })));
    }

    // A fresh login supersedes every earlier session: revoke them all
    // before issuing, so a token stolen before this login dies with the
    // rotation, and the token minted below carries the bumped version.
    revoke_all_user_sessions(container.as_ref(), &user.id).await?;

    // Get profile ID
    let profile = container
        .profiles
        .find_by_user_id(&user.id)
        .await
        .map_err(AppError::Database)?
        .ok_or(AppError::Internal(
            t!("users.profile_not_found").into_owned(),
        ))?;
    // Fetch the user roles for the response payload. Cached for 10 min (see
    // P3); explicit invalidation on role changes.
    let roles = get_cached_user_roles(&container, &user.id).await?;
    // The role carried by the token is derived from the effective permissions
    // of the subject, never from the role names.
    let ability = user_ability(container.as_ref(), user.id).await?;

    // Generate tokens
    let access_token =
        issue_access_token(container.as_ref(), user.id, profile.id, &ability).await?;
    let (new_refresh, refresh_token_plain) = build_refresh_token(container.as_ref(), user.id, &req);
    let ip = peer_ip(&req);

    // Upgrade password hash if using outdated Argon2 parameters. The
    // repository stores the hash and records the login in one transaction, so
    // the counters never advance for a hash that failed to persist.
    if needs_rehash(&user.encrypted_password, container.config.as_ref()) {
        let new_hash = match rehash_password(&body.password, container.config.as_ref()) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(
                    event = "auth.login.rehash_error",
                    user_id = %user.id,
                    error = %e,
                    "password rehash error"
                );
                // Non-fatal: continue with old hash
                user.encrypted_password.clone()
            },
        };
        container
            .users
            .rehash_password_and_record_login(&user.id, &new_hash, ip)
            .await
            .map_err(AppError::Database)?;
    } else {
        // No rehash needed, just record successful login
        container
            .users
            .record_successful_login(&user.id, ip)
            .await
            .map_err(AppError::Database)?;
    }

    container
        .refresh_tokens
        .create(&new_refresh)
        .await
        .map_err(AppError::Database)?;

    tracing::info!(
        event = "auth.login.success",
        user_id = %user.id,
        ip = request_ip.map(|ip| ip.to_string()).as_deref().unwrap_or("unknown"),
        user_agent = user_agent.as_deref().unwrap_or("unknown"),
        "login success"
    );

    let mut response = HttpResponse::Ok();
    response.cookie(build_refresh_cookie(
        container.config.as_ref(),
        &refresh_token_plain,
    ));
    response.cookie(clear_legacy_refresh_cookie(container.config.as_ref()));

    Ok(response.json(AuthResponse {
        access_token,
        token_type: "Bearer",
        expires_in: container.config.jwt_access_expiry_secs,
        user: build_user_info(
            container.config.as_ref(),
            &user,
            profile.id,
            roles,
            ability.permissions().can.into_iter().collect(),
        )?,
    }))
}

// POST /api/v1/auth/refresh
/// Rotate the refresh token cookie and return a fresh access token.
///
/// The endpoint reads the `refresh_token` cookie, validates the digest,
/// revokes the presented token, issues a new one (cookie rotation), and
/// returns a brand-new access token. Returns `401` if no valid refresh
/// token is present.
#[utoipa::path(
    post,
    path = "/api/v1/auth/refresh",
    tag = "auth",
    responses(
        (
            status = 200,
            description = "New access token issued; refresh cookie rotated",
            body = AuthResponse,
            headers(
                ("Set-Cookie" = String, description = "Rotated `refresh_token` cookie")
            )
        ),
        (status = 401, description = "Missing or invalid refresh token")
    )
)]
#[post("/refresh")]
pub async fn refresh(
    container: web::Data<AppContainer>,
    req: HttpRequest,
) -> AppResult<HttpResponse> {
    let refresh_tokens = extract_refresh_cookies(&req);
    if refresh_tokens.is_empty() {
        tracing::warn!(
            event = "auth.refresh.invalid_token",
            ip = extract_client_ip(&req, &container.config.trusted_proxies)
                .map(|ip| ip.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            user_agent = request_user_agent(&req).as_deref().unwrap_or("unknown"),
            "refresh failed: missing refresh token cookie"
        );
        return Err(AppError::Unauthorized(
            t!("auth.missing_token").into_owned(),
        ));
    }

    // Try each presented cookie until one rotates; a reuse signal only
    // punishes when nothing rotated (see rotate_presented_refresh_token).
    let (rotated_result, reuse_user_id) = rotate_presented_refresh_token(
        container.as_ref(),
        refresh_tokens,
        "auth.refresh.token_reuse_detected",
    )
    .await?;

    let (rotated, new_refresh_plain) = match rotated_result {
        Some(rotated) => rotated,
        None => {
            // Nothing rotated and a reuse was seen: confirmed replay, so
            // the whole family dies now (epoch bump + refresh revocation).
            if let Some(user_id) = reuse_user_id {
                revoke_all_user_sessions(container.as_ref(), &user_id).await?;
            }
            tracing::warn!(
                event = "auth.refresh.invalid_token",
                ip = extract_client_ip(&req, &container.config.trusted_proxies)
                    .map(|ip| ip.to_string())
                    .unwrap_or_else(|| "unknown".to_string()),
                user_agent = request_user_agent(&req).as_deref().unwrap_or("unknown"),
                "refresh failed: invalid or missing token"
            );
            return Err(AppError::Unauthorized(
                t!("auth.validation.token_invalid").into_owned(),
            ));
        },
    };

    // Get user
    let user = container
        .users
        .find(&rotated.user_id)
        .await
        .map_err(AppError::Database)?;

    // A locked/unconfirmed account must not obtain new access tokens. The
    // rotated token is revoked as well so the session dies here instead of
    // lingering until its natural expiry.
    if let Some(reason) = session_block_reason(&user, container.config.as_ref()) {
        tracing::warn!(
            event = "auth.refresh.blocked",
            block_reason = ?reason,
            user_id = %user.id,
            "refresh blocked: invalid account state"
        );
        if let Err(e) = container.refresh_tokens.revoke(&rotated.id).await {
            tracing::warn!(
                event = "auth.refresh.revoke_failed",
                error = %e,
                user_id = %user.id,
                "failed to revoke rotated refresh token for blocked account"
            );
        }
        return Err(session_block_error(reason));
    }

    // Get profile
    let profile = container
        .profiles
        .find_by_user_id(&user.id)
        .await
        .map_err(AppError::Database)?
        .ok_or(AppError::Internal(
            t!("users.profile_not_found").into_owned(),
        ))?;
    if let Err(error) =
        ensure_access_token_issuance_allowed(container.as_ref(), user.id, &req).await
    {
        let _ = container.refresh_tokens.revoke(&rotated.id).await;
        return Err(error);
    }

    // The role of the new access token follows the effective permissions of
    // the subject (see login note above).
    let ability = user_ability(container.as_ref(), user.id).await?;

    // Generate new access token
    let access_token =
        issue_access_token(container.as_ref(), user.id, profile.id, &ability).await?;

    tracing::info!(
        event = "auth.refresh.success",
        user_id = %user.id,
        "access token refreshed"
    );

    let mut response = HttpResponse::Ok();
    response.cookie(build_refresh_cookie(
        container.config.as_ref(),
        &new_refresh_plain,
    ));
    response.cookie(clear_legacy_refresh_cookie(container.config.as_ref()));

    Ok(response.json(serde_json::json!({
        "access_token": access_token,
        "token_type": "Bearer",
        "expires_in": container.config.jwt_access_expiry_secs,
    })))
}

/// Try each presented refresh cookie until one rotates.
///
/// A reuse signal (a token revoked inside the grace window) is only
/// *recorded*: browsers can present a stale same-name cookie beside the
/// valid one, and ordering alone must not kill the session family. The
/// caller punishes only when nothing rotated. Returns the rotated pair
/// (if any) plus the first reuse user id seen.
async fn rotate_presented_refresh_token(
    container: &AppContainer,
    refresh_tokens: Vec<String>,
    reuse_event: &'static str,
) -> AppResult<(Option<(RefreshToken, String)>, Option<Uuid>)> {
    let mut reuse_user_id: Option<Uuid> = None;
    for refresh_token in refresh_tokens {
        match container
            .refresh_tokens
            .rotate_token(
                &refresh_token,
                container.config.jwt_refresh_expiry_secs,
                &container.config.refresh_token_hash_salt,
            )
            .await
        {
            Ok(RotationOutcome::Rotated { token, plaintext }) => {
                return Ok((Some((token, plaintext)), reuse_user_id));
            },
            Ok(RotationOutcome::NotFound) => continue,
            Ok(RotationOutcome::ReuseDetected { user_id }) => {
                tracing::warn!(
                    event = reuse_event,
                    user_id = %user_id,
                    "Refresh token replayed after rotation; punishment deferred until every presented cookie was tried"
                );
                if reuse_user_id.is_none() {
                    reuse_user_id = Some(user_id);
                }
            },
            Err(error) => return Err(AppError::Database(error)),
        }
    }
    Ok((None, reuse_user_id))
}

async fn session_impl(
    container: web::Data<AppContainer>,
    req: HttpRequest,
) -> AppResult<HttpResponse> {
    let refresh_tokens = extract_refresh_cookies(&req);
    if refresh_tokens.is_empty() {
        return Err(AppError::Unauthorized(
            t!("auth.missing_token").into_owned(),
        ));
    }

    let (rotated_result, reuse_user_id) = rotate_presented_refresh_token(
        container.as_ref(),
        refresh_tokens,
        "auth.session.token_reuse_detected",
    )
    .await?;

    let (rotated, new_refresh_plain) = match rotated_result {
        Some(rotated) => rotated,
        None => {
            // Nothing rotated and a reuse was seen: confirmed replay, so
            // the whole family dies now (epoch bump + refresh revocation).
            if let Some(user_id) = reuse_user_id {
                revoke_all_user_sessions(container.as_ref(), &user_id).await?;
            }
            return Err(AppError::Unauthorized(
                t!("auth.validation.token_invalid").into_owned(),
            ));
        },
    };

    let user = container
        .users
        .find(&rotated.user_id)
        .await
        .map_err(AppError::Database)?;

    // A locked/unconfirmed account must not obtain new access tokens even
    // with a valid refresh cookie.
    if let Some(reason) = session_block_reason(&user, container.config.as_ref()) {
        tracing::warn!(
            event = "auth.session.blocked",
            block_reason = ?reason,
            user_id = %user.id,
            "session blocked: invalid account state"
        );
        let _ = container.refresh_tokens.revoke(&rotated.id).await;
        return Err(session_block_error(reason));
    }

    let profile = match container
        .profiles
        .find_by_user_id(&user.id)
        .await
        .map_err(AppError::Database)?
    {
        Some(profile) => profile,
        None => {
            let _ = container.refresh_tokens.revoke(&rotated.id).await;
            return Err(AppError::Internal(
                t!("users.profile_not_found").into_owned(),
            ));
        },
    };

    if let Err(error) =
        ensure_access_token_issuance_allowed(container.as_ref(), user.id, &req).await
    {
        let _ = container.refresh_tokens.revoke(&rotated.id).await;
        return Err(error);
    }

    // The roles feed the response payload, the role of the issued token
    // follows the effective permissions (see login note above).
    let roles = get_cached_user_roles(&container, &user.id).await?;
    let ability = user_ability(container.as_ref(), user.id).await?;
    let access_token =
        issue_access_token(container.as_ref(), user.id, profile.id, &ability).await?;
    let user_info = build_user_info(
        container.config.as_ref(),
        &user,
        profile.id,
        roles,
        ability.permissions().can.into_iter().collect(),
    )?;

    let mut response = HttpResponse::Ok();
    response.insert_header(("Cache-Control", "no-store"));
    response.cookie(build_refresh_cookie(
        container.config.as_ref(),
        &new_refresh_plain,
    ));
    response.cookie(clear_legacy_refresh_cookie(container.config.as_ref()));
    Ok(response.json(SessionResponse {
        access_token,
        token_type: "Bearer",
        expires_in: container.config.jwt_access_expiry_secs,
        user: user_info,
    }))
}

// GET /api/v1/auth/session
/// Return the current session: validates the refresh token cookie and returns
/// a fresh access token alongside the authenticated user profile.
#[utoipa::path(
    get,
    path = "/api/v1/auth/session",
    tag = "auth",
    responses(
        (status = 200, description = "Active session", body = SessionResponse),
        (status = 401, description = "Missing or invalid refresh token")
    )
)]
#[get("/session")]
pub async fn session(
    container: web::Data<AppContainer>,
    req: HttpRequest,
) -> AppResult<HttpResponse> {
    session_impl(container, req).await
}

// GET /api/v1/auth/session/
/// Trailing-slash alias for `/api/v1/auth/session`.
#[utoipa::path(
    get,
    path = "/api/v1/auth/session/",
    tag = "auth",
    responses(
        (status = 200, description = "Active session", body = SessionResponse),
        (status = 401, description = "Missing or invalid refresh token")
    )
)]
#[get("/session/")]
pub async fn session_trailing(
    container: web::Data<AppContainer>,
    req: HttpRequest,
) -> AppResult<HttpResponse> {
    session_impl(container, req).await
}

// POST /api/v1/auth/logout
/// Log the user out by blacklisting the bearer access token (if present)
/// and revoking every refresh token cookie the request carried.
#[utoipa::path(
    post,
    path = "/api/v1/auth/logout",
    tag = "auth",
    responses(
        (status = 200, description = "Logged out; refresh cookie cleared"),
        (status = 401, description = "Authentication required")
    ),
    security(("bearer_auth" = []))
)]
#[post("/logout")]
pub async fn logout(
    req: HttpRequest,
    container: web::Data<AppContainer>,
) -> AppResult<HttpResponse> {
    logout_handler(req, container.as_ref()).await
}

/// The subject of a Bearer token that verified signature, use, audience
/// and the revocation rule. Anything less proves nothing about identity
/// and must not aim a credential bump at a guessed subject.
async fn verified_logout_subject(container: &AppContainer, token: &str) -> Option<Uuid> {
    let result = crate::middleware::auth::verify_token_with_secrets(
        token,
        &container.config.jwt_secrets,
        crate::middleware::auth::ACCESS_TOKEN_USE,
        &container.config.jwt_audience,
    )
    .ok()?;

    let token_hash = crate::repositories::access_token_blacklist::hash_token_for_blacklist(token);
    let answers = crate::middleware::token_revocation::RevocationAnswers {
        blacklisted: container
            .access_token_blacklist
            .is_blacklisted(&token_hash)
            .await,
        epoch: container
            .access_token_blacklist
            .credential_epoch(&result.claims.sub)
            .await,
    };
    let credential_version_answer = container
        .access_token_blacklist
        .credential_version(&result.claims.sub)
        .await;

    match crate::middleware::token_revocation::decide_revocation_with_credential_version(
        &answers,
        result.claims.iat,
        result.claims.credential_version,
        credential_version_answer,
    ) {
        crate::middleware::token_revocation::RevocationOutcome::Valid => Some(result.claims.sub),
        _ => None,
    }
}

async fn logout_handler(req: HttpRequest, container: &AppContainer) -> AppResult<HttpResponse> {
    // Extract access token from Authorization header for blacklisting
    let access_token = req
        .headers()
        .get(actix_web::http::header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|t| t.to_string());

    // Revoke first, report failure honestly: with a verified Bearer the
    // logout ends every session of the user (all devices); without one,
    // only the sessions this request presented a refresh cookie for can
    // be revoked, because no trustworthy identity is available.
    let revoked_count = match match &access_token {
        Some(token) => verified_logout_subject(container, token).await,
        None => None,
    } {
        Some(user_id) => revoke_all_user_sessions(container, &user_id).await?,
        None => {
            let mut revoked = 0usize;
            for refresh_token in extract_refresh_cookies(&req) {
                if let Ok(Some(stored)) = container
                    .refresh_tokens
                    .find_valid_by_token(&refresh_token, &container.config.refresh_token_hash_salt)
                    .await
                {
                    container
                        .refresh_tokens
                        .revoke(&stored.id)
                        .await
                        .map_err(AppError::Database)?;
                    revoked += 1;
                }
            }
            revoked
        },
    };

    // Blacklist the access token last, fail-closed: a blacklist outage
    // surfaces as an error instead of a fake logout success. A retry
    // re-runs the (now empty) refresh loop and blacklists again.
    if let Some(token) = &access_token {
        let token_hash =
            crate::repositories::access_token_blacklist::hash_token_for_blacklist(token);
        let ttl = container.config.jwt_access_expiry_secs as u64;
        container
            .access_token_blacklist
            .add(&token_hash, ttl)
            .await
            .map_err(|error| {
                tracing::error!(
                    event = "auth.logout.blacklist_failed",
                    error = %error,
                    "failed to blacklist access token on logout"
                );
                AppError::Internal(t!("errors.internal").into_owned())
            })?;
    }

    let mut response = HttpResponse::Ok();
    response.cookie(clear_refresh_cookie(container.config.as_ref()));
    response.cookie(clear_legacy_refresh_cookie(container.config.as_ref()));

    tracing::info!(
        event = "auth.logout.success",
        revoked_tokens = revoked_count,
        ip = extract_client_ip(&req, &container.config.trusted_proxies)
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "unknown".to_string()),
        "logout success"
    );

    Ok(response.json(serde_json::json!({
        "message": t!("auth.logout.success")
    })))
}

// POST /api/v1/auth/recover
/// Initiate the password recovery flow.
///
/// Always returns `200 OK` with a generic success message to prevent email
/// enumeration; the reset email is sent only when the address matches a real
/// account.
#[utoipa::path(
    post,
    path = "/api/v1/auth/recover",
    tag = "auth",
    request_body = RecoverRequest,
    responses(
        (status = 200, description = "Recovery email accepted for processing"),
        (status = 400, description = "Validation error"),
        (status = 429, description = "Too many requests")
    )
)]
#[post("/recover")]
pub async fn recover_password(
    req: HttpRequest,
    container: web::Data<AppContainer>,
    body: web::Json<RecoverRequest>,
) -> AppResult<HttpResponse> {
    recover_password_handler(req, container, body).await
}

// POST /api/v1/auth/forgot-password (semantic alias for /auth/recover)
/// Semantic alias for `/api/v1/auth/recover`.
#[utoipa::path(
    post,
    path = "/api/v1/auth/forgot-password",
    tag = "auth",
    request_body = RecoverRequest,
    responses(
        (status = 200, description = "Recovery email accepted for processing"),
        (status = 400, description = "Validation error"),
        (status = 429, description = "Too many requests")
    )
)]
#[post("/forgot-password")]
pub async fn forgot_password(
    req: HttpRequest,
    container: web::Data<AppContainer>,
    body: web::Json<RecoverRequest>,
) -> AppResult<HttpResponse> {
    recover_password_handler(req, container, body).await
}

async fn recover_password_handler(
    req: HttpRequest,
    container: web::Data<AppContainer>,
    body: web::Json<RecoverRequest>,
) -> AppResult<HttpResponse> {
    // Get locale from request for localized emails
    let locale = crate::middleware::locale::RequestLocale::from_request(&req);

    body.validate()
        .map_err(|e| AppError::Validation(first_validation_error_message(&e)))?;

    let security = SecurityService::from_config(container.config.as_ref())?;
    let normalized_email = security.normalize_email(&body.email);
    let email_lookup = security.protect_email(&normalized_email)?;

    // Always execute the same code path to prevent email enumeration attacks
    // Generate token and attempt DB update regardless of user existence
    let token = Uuid::new_v4().to_string();
    let now = OffsetDateTime::now_utc();
    let token_digest = hash_token(&token, &container.config.refresh_token_hash_salt);

    // Attempt to find user and create reset token
    // If user doesn't exist, this will silently fail (0 rows updated)
    if let Ok(Some(user)) = container
        .users
        .find_by_email(&email_lookup.blind_index)
        .await
    {
        let _ = container
            .users
            .create_password_reset_token(&user.id, &token_digest, now)
            .await;
    }

    // Always attempt to send email (will fail silently for non-existent users)
    // This ensures the same timing regardless of user existence.
    // The send happens outside the request path: the response never waits for
    // the mail relay, and a slow relay cannot be used to pin down workers.
    let email_service = container.email_service.clone();
    let recipient = body.email.clone();
    let email_locale = locale.clone();
    crate::utils::background::spawn_background(async move {
        if let Err(error) = email_service
            .send_password_reset_email(&recipient, &token, &email_locale)
            .await
        {
            tracing::debug!("password reset email delivery skipped or failed: {}", error);
        }
    });

    tracing::info!(
        event = "auth.recover.requested",
        email_fingerprint = %fingerprint_value(&email_lookup.blind_index),
        "password recovery requested"
    );

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "message": t!("auth.recover.email_sent")
    })))
}

// POST /api/v1/auth/reset
/// Complete the password recovery flow: exchange the reset token (sent via
/// email) for a new password. All existing refresh tokens are revoked on
/// success and a password-changed notification is dispatched.
#[utoipa::path(
    post,
    path = "/api/v1/auth/reset",
    tag = "auth",
    request_body = ResetPasswordRequest,
    responses(
        (status = 200, description = "Password updated"),
        (status = 400, description = "Invalid token, expired token, or validation error")
    )
)]
#[post("/reset")]
pub async fn reset_password(
    req: HttpRequest,
    container: web::Data<AppContainer>,
    body: web::Json<ResetPasswordRequest>,
) -> AppResult<HttpResponse> {
    // Get locale from request for localized errors
    let locale = crate::middleware::locale::RequestLocale::from_request(&req);

    body.validate()
        .map_err(|e| AppError::Validation(first_validation_error_message(&e)))?;

    if body.password != body.password_confirmation {
        return Err(AppError::Validation(
            t!("auth.password.mismatch", locale = locale).into_owned(),
        ));
    }

    let token_digest = hash_token(&body.token, &container.config.refresh_token_hash_salt);

    // Perform token lookup and validation in constant time to prevent
    // timing attacks that could distinguish between invalid/expired/valid tokens.
    // All paths execute the same database queries and checks.
    let user_opt = container
        .users
        .find_by_reset_token_digest(&token_digest)
        .await
        .map_err(AppError::Database)?;

    let now = OffsetDateTime::now_utc();
    let mut valid = false;
    let mut user_id: Option<uuid::Uuid> = None;

    if let Some(user) = user_opt
        && let Some(sent_at) = user.reset_password_sent_at
    {
        // Token exists and has a sent_at timestamp - check expiry
        let duration = now - sent_at;
        // Use constant-time comparison: always compute, don't branch on result
        let is_expired = duration > TimeDuration::hours(2);
        // Store user_id only if not expired (but still compute duration)
        if !is_expired {
            valid = true;
            user_id = Some(user.id);
        }
    }

    // Always log at the same level to avoid timing leaks through log volume
    if !valid {
        tracing::warn!(
            event = "auth.reset.invalid_or_expired_token",
            "password reset failed: token invalid or expired"
        );
        return Err(AppError::BadRequest(
            t!("auth.reset.token_invalid").into_owned(),
        ));
    }

    // At this point, we have a valid user_id: the branch above refused every
    // invalid token, so the refusal repeats here instead of asserting.
    let Some(user_id) = user_id else {
        return Err(AppError::BadRequest(
            t!("auth.reset.token_invalid").into_owned(),
        ));
    };

    validate_password_strength(&body.password, &locale)?;
    let hashed_password = hash_password(&body.password, container.config.as_ref())?;
    bump_credential_epoch(container.as_ref(), &user_id, "auth.epoch_set_failed").await?;
    // Consume atomically: the digest match and expiry cutoff ride inside
    // the UPDATE, so of two concurrent resets with the same token exactly
    // one wins (the loser affects zero rows and falls into the refusal
    // below) instead of both overwriting the password.
    let affected_rows = container
        .users
        .consume_reset_token(
            &user_id,
            &token_digest,
            &hashed_password,
            now - TimeDuration::hours(2),
        )
        .await
        .map_err(AppError::Database)?;

    if affected_rows == 0 {
        tracing::warn!(
            event = "auth.reset.invalid_token_rows",
            user_id = %user_id,
            "password reset failed: no rows updated"
        );
        return Err(AppError::BadRequest(
            t!("auth.reset.token_invalid").into_owned(),
        ));
    }

    let revoked_tokens = revoke_refresh_tokens(container.as_ref(), &user_id).await?;

    // Send password reset confirmation email
    let security = SecurityService::from_config(container.config.as_ref())?;
    let user = container
        .users
        .find(&user_id)
        .await
        .map_err(AppError::Database)?;
    let email = security.decrypt_user_email(&user)?;
    // Get locale from request for localized emails
    let locale = crate::middleware::locale::RequestLocale::from_request(&req);
    let email_service = container.email_service.clone();
    if let Err(error) = email_service
        .send_password_changed_notification(&email, &locale)
        .await
    {
        tracing::warn!("password reset confirmation email failed: {}", error);
    }

    tracing::info!(
        event = "auth.reset.success",
        user_id = %user_id,
        revoked_tokens,
        "password reset success"
    );

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "message": t!("auth.reset.success")
    })))
}

// POST /api/v1/auth/2fa/setup
/// Initialise TOTP two-factor authentication for the current user.
///
/// Generates a fresh secret and a corresponding `otpauth://` URL suitable for
/// any standard authenticator app. The secret is stored but 2FA is **not**
/// enabled until `POST /2fa/enable` succeeds with a valid TOTP code.
#[utoipa::path(
    post,
    path = "/api/v1/auth/2fa/setup",
    tag = "auth",
    request_body = Setup2FARequest,
    responses(
        (status = 200, description = "TOTP secret and provisioning URL issued"),
        (status = 400, description = "2FA already enabled; step-up verification required"),
        (status = 401, description = "Authentication required")
    ),
    security(("bearer_auth" = []))
)]
#[post("/2fa/setup")]
pub async fn setup_2fa(
    user: AuthUser,
    container: web::Data<AppContainer>,
    body: web::Json<Setup2FARequest>,
) -> AppResult<HttpResponse> {
    use totp_rs::{Algorithm as TotpAlgorithm, Secret, TOTP};

    let user_data = container
        .users
        .find(&user.claims().sub)
        .await
        .map_err(AppError::Database)?;

    // If 2FA is already enabled, require step-up verification (current TOTP code)
    if user_data.is_otp_enabled() {
        let otp_code = body
            .otp_code
            .as_ref()
            .ok_or_else(|| AppError::BadRequest(t!("auth.2fa.step_up_required").into_owned()))?;

        let stored_secret = user_data
            .otp_secret
            .as_ref()
            .ok_or_else(|| AppError::Internal(t!("auth.2fa.invalid_secret").into_owned()))?;
        let secret = decrypt_otp_secret(
            container.config.as_ref(),
            &user_data.id,
            stored_secret,
            user_data.otp_key_version,
        )?;

        if let Err(error) = verify_totp(&secret, otp_code) {
            record_failed_auth_attempt(container.as_ref(), &user.claims().sub).await?;
            return Err(error);
        }
    }

    let secret = Secret::generate_secret();
    let secret_base32 = secret.to_encoded().to_string();
    let security = SecurityService::from_config(container.config.as_ref())?;
    let current_email = security.decrypt_user_email(&user_data)?;

    // The secret is stored base32-encoded; a value an operator wrote by hand
    // must fail the request, not abort the process.
    let secret_bytes = secret
        .to_bytes()
        .map_err(|e| AppError::Internal(format!("Invalid TOTP secret: {}", e)))?;

    let totp = TOTP::new(
        TotpAlgorithm::SHA256,
        6,
        1,
        30,
        secret_bytes,
        Some(container.config.totp_issuer.clone()),
        current_email,
    )
    .map_err(|e| AppError::Internal(format!("TOTP error: {}", e)))?;

    let qr_code_url = totp.get_url();

    // Store an encrypted secret temporarily (not enabled until verified).
    let (encrypted_secret, key_version) = encrypt_otp_secret(
        container.config.as_ref(),
        &user.claims().sub,
        &secret_base32,
    )?;
    container
        .users
        .set_otp_secret(&user.claims().sub, &encrypted_secret, key_version)
        .await
        .map_err(AppError::Database)?;

    tracing::info!(
        event = "auth.2fa.setup",
        user_id = %user.claims().sub,
        "2fa setup initialized"
    );

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "secret": secret_base32,
        "qr_code_url": qr_code_url,
        "message": t!("auth.2fa.setup_instructions")
    })))
}

// POST /api/v1/auth/2fa/enable
/// Confirm a TOTP code and enable 2FA for the current user.
///
/// Returns a set of one-time backup codes. All refresh tokens for the user
/// are revoked on success.
#[utoipa::path(
    post,
    path = "/api/v1/auth/2fa/enable",
    tag = "auth",
    request_body = Enable2FARequest,
    responses(
        (status = 200, description = "2FA enabled; backup codes returned"),
        (status = 400, description = "Setup not initiated or invalid code"),
        (status = 401, description = "Authentication required or invalid TOTP code")
    ),
    security(("bearer_auth" = []))
)]
#[post("/2fa/enable")]
pub async fn enable_2fa(
    req: HttpRequest,
    user: AuthUser,
    container: web::Data<AppContainer>,
    body: web::Json<Enable2FARequest>,
) -> AppResult<HttpResponse> {
    // Get locale from request for localized emails
    let locale = crate::middleware::locale::RequestLocale::from_request(&req);

    body.validate()
        .map_err(|e| AppError::Validation(first_validation_error_message(&e)))?;

    let user_id = user.claims().sub;

    let user_data = container
        .users
        .find(&user_id)
        .await
        .map_err(AppError::Database)?;

    let stored_secret = user_data
        .otp_secret
        .as_ref()
        .ok_or_else(|| AppError::BadRequest(t!("auth.2fa.setup_not_initiated").into_owned()))?;
    let secret = decrypt_otp_secret(
        container.config.as_ref(),
        &user_data.id,
        stored_secret,
        user_data.otp_key_version,
    )?;

    if let Err(error) = verify_totp(&secret, &body.otp_code) {
        record_failed_auth_attempt(container.as_ref(), &user_id).await?;
        return Err(error);
    }

    // Generate backup codes with higher entropy (8 mixed-case chars from
    // the 62-symbol alphabet = ~48 bits; never fold case, see
    // generate_backup_codes).
    let backup_codes_plain = crate::services::token_service::generate_backup_codes();

    // Hash backup codes before storing (using same Argon2id as passwords)
    let backup_codes_hashed: Vec<String> = backup_codes_plain
        .iter()
        .map(|code| hash_password(code, container.config.as_ref()))
        .collect::<Result<Vec<_>, _>>()?;

    // Store hashed backup codes (wrapped in Option for DB schema compatibility)
    let backup_codes_for_storage: Vec<Option<String>> =
        backup_codes_hashed.into_iter().map(Some).collect();

    bump_credential_epoch(container.as_ref(), &user_id, "auth.epoch_set_failed").await?;

    container
        .users
        .enable_2fa(&user_id, &backup_codes_for_storage)
        .await
        .map_err(AppError::Database)?;

    let revoked_tokens = revoke_refresh_tokens(container.as_ref(), &user_id).await?;

    // Send an activation notice; reusable secrets are returned only in this
    // authenticated response and are never sent by email.
    let security = SecurityService::from_config(container.config.as_ref())?;
    let email = security.decrypt_user_email(&user_data)?;

    let email_service = container.email_service.clone();
    if let Err(error) = email_service.send_2fa_setup_email(&email, &locale).await {
        tracing::warn!("2fa setup email delivery failed: {}", error);
    }

    tracing::info!(
        event = "auth.2fa.enabled",
        user_id = %user_id,
        revoked_tokens,
        "2fa enabled"
    );

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "message": t!("auth.2fa.setup_success"),
        "backup_codes": backup_codes_plain,
        "warning": t!("auth.2fa.backup_codes_warning")
    })))
}

// POST /api/v1/auth/2fa/disable
/// Disable 2FA for the current user after validating a fresh TOTP code.
#[utoipa::path(
    post,
    path = "/api/v1/auth/2fa/disable",
    tag = "auth",
    request_body = Enable2FARequest,
    responses(
        (status = 200, description = "2FA disabled"),
        (status = 400, description = "2FA was not enabled or invalid code"),
        (status = 401, description = "Authentication required or invalid TOTP code")
    ),
    security(("bearer_auth" = []))
)]
#[post("/2fa/disable")]
pub async fn disable_2fa(
    user: AuthUser,
    container: web::Data<AppContainer>,
    body: web::Json<Enable2FARequest>,
) -> AppResult<HttpResponse> {
    body.validate()
        .map_err(|e| AppError::Validation(first_validation_error_message(&e)))?;

    let user_id = user.claims().sub;

    let user_data = container
        .users
        .find(&user_id)
        .await
        .map_err(AppError::Database)?;

    let stored_secret = user_data
        .otp_secret
        .as_ref()
        .ok_or_else(|| AppError::BadRequest(t!("auth.2fa.not_enabled").into_owned()))?;
    let secret = decrypt_otp_secret(
        container.config.as_ref(),
        &user_data.id,
        stored_secret,
        user_data.otp_key_version,
    )?;

    if let Err(error) = verify_totp(&secret, &body.otp_code) {
        record_failed_auth_attempt(container.as_ref(), &user_id).await?;
        return Err(error);
    }

    bump_credential_epoch(container.as_ref(), &user_id, "auth.epoch_set_failed").await?;

    container
        .users
        .disable_2fa(&user_id)
        .await
        .map_err(AppError::Database)?;

    let revoked_tokens = revoke_refresh_tokens(container.as_ref(), &user_id).await?;

    tracing::info!(
        event = "auth.2fa.disabled",
        user_id = %user_id,
        revoked_tokens,
        "2fa disabled"
    );

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "message": t!("auth.2fa.disabled_success")
    })))
}

// POST /api/v1/auth/change-password
/// Change the current user's password.
///
/// Requires the current password (re-verified under Argon2id) and the new
/// password (subject to strength policy). All refresh tokens are revoked
/// and a password-changed notification is dispatched.
#[utoipa::path(
    post,
    path = "/api/v1/auth/change-password",
    tag = "auth",
    request_body = ChangePasswordRequest,
    responses(
        (status = 200, description = "Password changed"),
        (status = 400, description = "Validation error"),
        (status = 401, description = "Authentication required or invalid current password")
    ),
    security(("bearer_auth" = []))
)]
#[post("/change-password")]
pub async fn change_password(
    req: HttpRequest,
    user: AuthUser,
    container: web::Data<AppContainer>,
    body: web::Json<ChangePasswordRequest>,
) -> AppResult<HttpResponse> {
    // Get locale from request for localized errors/emails
    let locale = crate::middleware::locale::RequestLocale::from_request(&req);

    body.validate()
        .map_err(|e| AppError::Validation(first_validation_error_message(&e)))?;

    if body.new_password != body.password_confirmation {
        return Err(AppError::Validation(
            t!("auth.password.mismatch", locale = locale).into_owned(),
        ));
    }

    let user_id = user.claims().sub;

    let user_data = container
        .users
        .find(&user_id)
        .await
        .map_err(AppError::Database)?;

    if !verify_password(&body.current_password, &user_data.encrypted_password)? {
        record_failed_auth_attempt(container.as_ref(), &user_id).await?;
        tracing::warn!(
            event = "auth.password.change_invalid_current",
            user_id = %user_id,
            "change password failed: invalid current password"
        );
        return Err(AppError::Unauthorized(
            t!("auth.password.invalid_current").into_owned(),
        ));
    }

    validate_password_strength(&body.new_password, &locale)?;
    let hashed = hash_password(&body.new_password, container.config.as_ref())?;

    bump_credential_epoch(container.as_ref(), &user_id, "auth.epoch_set_failed").await?;

    container
        .users
        .update_password(&user_id, &hashed)
        .await
        .map_err(AppError::Database)?;

    let revoked_tokens = revoke_refresh_tokens(container.as_ref(), &user_id).await?;

    // Send password changed notification email
    let security = SecurityService::from_config(container.config.as_ref())?;
    let email = security.decrypt_user_email(&user_data)?;
    let email_service = container.email_service.clone();
    if let Err(error) = email_service
        .send_password_changed_notification(&email, &locale)
        .await
    {
        tracing::warn!("password changed notification email failed: {}", error);
    }

    tracing::info!(
        event = "auth.password.changed",
        user_id = %user_id,
        revoked_tokens,
        "password changed"
    );

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "message": t!("auth.password.changed_success")
    })))
}

// GET /api/v1/auth/me
/// Return the id and decrypted email of the currently authenticated user.
#[utoipa::path(
    get,
    path = "/api/v1/auth/me",
    tag = "auth",
    responses(
        (status = 200, description = "Authenticated user capabilities", body = MeResponse),
        (status = 401, description = "Authentication required")
    ),
    security(("bearer_auth" = []))
)]
#[get("/me")]
pub async fn me(
    user: AuthUser,
    container: web::Data<AppContainer>,
    ability: CurrentAbility,
) -> AppResult<HttpResponse> {
    let user_data = container
        .users
        .find(&user.claims().sub)
        .await
        .map_err(AppError::Database)?;
    ensure_account_active(&user_data, container.config.as_ref())?;
    let security = SecurityService::from_config(container.config.as_ref())?;
    let current_email = security.decrypt_user_email(&user_data)?;

    // The capabilities the frontend reads, all derived from the grants of the
    // database: the role names, the effective class level permissions and the
    // presentation role. Nothing here comes from the token claims.
    let roles = container
        .users
        .get_user_roles(&user.claims().sub)
        .await
        .map_err(AppError::Database)?;
    let permissions = ability.permissions().can;
    let role = crate::authz::effective_role::effective_role(&ability);

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "id": user.claims().sub,
        "email": current_email,
        "roles": roles,
        "permissions": permissions,
        "role": role.as_i32(),
    })))
}

// -- Helpers

fn build_user_info(
    config: &AppConfig,
    user: &User,
    profile_id: Uuid,
    roles: Vec<String>,
    permissions: Vec<String>,
) -> AppResult<UserInfo> {
    let security = SecurityService::from_config(config)?;
    let email = security.decrypt_user_email(user)?;

    Ok(UserInfo {
        id: user.id,
        email,
        profile_id,
        is_otp_enabled: user.is_otp_enabled(),
        roles,
        permissions,
    })
}

/// The numeric `role` claim carried by the access token.
///
/// The claim is a presentation value derived from the effective permissions
/// of the subject: it mirrors what the subject can do and never takes part in
/// an authorization decision.
fn primary_role_claim(current: &CurrentAbility) -> i32 {
    effective_role(current).as_i32()
}

/// Mints the access token of a session: the role claim mirrors the ability.
async fn issue_access_token(
    container: &AppContainer,
    user_id: Uuid,
    profile_id: Uuid,
    ability: &CurrentAbility,
) -> AppResult<String> {
    #[allow(clippy::get_first)]
    let active_kid = container.config.jwt_secrets.get(0).map(|k| k.kid.as_str());
    let credential_version = container
        .access_token_blacklist
        .credential_version(&user_id)
        .await
        .map_err(|error| {
            tracing::error!(
                event = "auth.credential_version_unavailable",
                user_id = %user_id,
                error = %error,
                "Credential version unavailable; failing closed"
            );
            AppError::Internal("Failed to verify session revocation".to_string())
        })?
        .unwrap_or(0);

    create_token_with_kid_and_credential_version(
        user_id,
        profile_id,
        primary_role_claim(ability),
        &container.config.jwt_secret,
        container.config.jwt_access_expiry_secs,
        "access",
        active_kid,
        &container.config.jwt_audience,
        Some(credential_version),
    )
}

/// The peer address as the `IpNet` the database stores.
fn peer_ip(req: &HttpRequest) -> Option<ipnet::IpNet> {
    req.peer_addr()
        .map(|addr| addr.ip().to_string())
        .and_then(|raw| {
            raw.parse::<ipnet::IpNet>()
                .inspect_err(|error| {
                    tracing::warn!(
                        event = "auth.ip_parse_error",
                        ip = %raw,
                        error = %error,
                        "Failed to parse trusted peer IP as IpNet"
                    );
                })
                .ok()
        })
}

/// Builds the refresh-token row of a new session and the plaintext the cookie
/// carries (the plaintext is never stored).
fn build_refresh_token(
    container: &AppContainer,
    user_id: Uuid,
    req: &HttpRequest,
) -> (NewRefreshToken, String) {
    let plaintext = generate_random_token(48);
    let now = OffsetDateTime::now_utc();
    let token = NewRefreshToken {
        id: Uuid::new_v4(),
        user_id,
        token_hash: hash_token(&plaintext, &container.config.refresh_token_hash_salt),
        device_info: request_user_agent(req),
        ip_address: req.peer_addr().map(|addr| addr.ip().to_string()),
        expires_at: now + TimeDuration::seconds(container.config.jwt_refresh_expiry_secs),
        created_at: now,
        updated_at: now,
    };
    (token, plaintext)
}

fn encrypt_otp_secret(
    config: &AppConfig,
    user_id: &Uuid,
    secret_base32: &str,
) -> AppResult<(String, i32)> {
    let encryption = OtpEncryption::from_config(config)?;
    let key_version = i32::try_from(encryption.current_version())
        .map_err(|_| AppError::Internal("OTP key version exceeds database range".to_string()))?;
    Ok((encryption.encrypt(user_id, secret_base32)?, key_version))
}

fn decrypt_otp_secret(
    config: &AppConfig,
    user_id: &Uuid,
    stored: &str,
    key_version: i32,
) -> AppResult<String> {
    if !OtpEncryption::is_encrypted(stored) {
        // Safe migration window. `rekey_otp_secrets` converts legacy values.
        return Ok(stored.to_string());
    }

    OtpEncryption::from_config(config)?.decrypt_stored(user_id, stored, key_version)
}

fn build_totp(secret_base32: &str) -> Option<totp_rs::TOTP> {
    use totp_rs::{Algorithm as TotpAlgorithm, Secret, TOTP};

    let secret = Secret::Encoded(secret_base32.to_string());
    TOTP::new(
        TotpAlgorithm::SHA256,
        6,
        1,
        30,
        secret.to_bytes().ok()?,
        None,
        "".to_string(),
    )
    .ok()
}

/// The 30-second step whose code equals `code` (accepting the same
/// ±1-step skew `check_current` allows), or `None` when no step in the
/// window matches.
fn verify_totp_step(secret_base32: &str, code: &str, now_unix: i64) -> Option<i64> {
    let totp = build_totp(secret_base32)?;
    let step = now_unix.div_euclid(30);
    for delta in -1..=1 {
        let matched_step = step + delta;
        let timestamp = matched_step * 30;
        if timestamp < 0 {
            continue;
        }
        let generated = totp.generate(timestamp as u64);
        if crate::utils::constant_time::constant_time_eq(&generated, code) {
            return Some(matched_step);
        }
    }
    None
}

fn verify_totp(secret_base32: &str, code: &str) -> AppResult<()> {
    match verify_totp_step(
        secret_base32,
        code,
        OffsetDateTime::now_utc().unix_timestamp(),
    ) {
        Some(_) => Ok(()),
        None => Err(AppError::Unauthorized("Invalid TOTP code".to_string())),
    }
}

/// Verify a second-factor TOTP code and claim its step: the same code
/// cannot be replayed for a second login inside its validity window.
/// The claim lives in Redis (SET NX with a TTL covering the window);
/// a cache outage fails open — the code still had to verify — rather
/// than locking 2FA users out with the cache down.
async fn verify_totp_and_claim(
    container: &AppContainer,
    user_id: &Uuid,
    secret_base32: &str,
    code: &str,
) -> AppResult<()> {
    let step = verify_totp_step(
        secret_base32,
        code,
        OffsetDateTime::now_utc().unix_timestamp(),
    )
    .ok_or_else(|| AppError::Unauthorized("Invalid TOTP code".to_string()))?;

    let key = format!("totp_used:{user_id}:{step}");
    match container
        .cache
        .set_with_ttl_if_absent(&key, &true, std::time::Duration::from_secs(120))
        .await
    {
        Ok(true) => Ok(()),
        Ok(false) => Err(AppError::Unauthorized("Invalid TOTP code".to_string())),
        Err(err) => {
            tracing::warn!(
                event = "auth.totp_claim_unavailable",
                user_id = %user_id,
                error = %err,
                "TOTP replay claim unavailable; accepting the verified code"
            );
            Ok(())
        },
    }
}

fn request_user_agent(req: &HttpRequest) -> Option<String> {
    req.headers()
        .get("User-Agent")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn fingerprint_value(value: &[u8]) -> String {
    value
        .iter()
        .take(6)
        .map(|byte| format!("{:02x}", byte))
        .collect::<Vec<String>>()
        .join("")
}

const REFRESH_COOKIE_NAME: &str = "refresh_token";
/// Scoped to the auth endpoints that consume it, so the cookie is not
/// tossed onto unrelated paths of the host.
const REFRESH_COOKIE_PATH: &str = "/api/v1/auth";
/// Earlier builds set the cookie at `/`; those copies are actively cleared.
const LEGACY_REFRESH_COOKIE_PATH: &str = "/";

fn build_refresh_cookie(config: &AppConfig, refresh_token: &str) -> Cookie<'static> {
    build_refresh_cookie_for_path(config, refresh_token, REFRESH_COOKIE_PATH)
}

fn build_refresh_cookie_for_path(
    config: &AppConfig,
    refresh_token: &str,
    path: &str,
) -> Cookie<'static> {
    let same_site = auth_cookie_same_site(config);
    let mut cookie = Cookie::build(REFRESH_COOKIE_NAME, refresh_token.to_owned())
        .http_only(true)
        .path(path.to_owned())
        .same_site(same_site)
        .max_age(Duration::seconds(config.jwt_refresh_expiry_secs));

    // Use `should_use_secure_cookies()` instead of `is_production_like()` so
    // that developers tunnelling through HTTPS proxies (ngrok, Cloudflare
    // Tunnel, etc.) can opt in via COOKIE_SECURE=true without changing the
    // environment name. The flag is always set in staging/production regardless.
    if config.should_use_secure_cookies() {
        cookie = cookie.secure(true);
    }

    cookie.finish()
}

fn clear_refresh_cookie(config: &AppConfig) -> Cookie<'static> {
    clear_refresh_cookie_for_path(config, REFRESH_COOKIE_PATH)
}

fn clear_legacy_refresh_cookie(config: &AppConfig) -> Cookie<'static> {
    clear_refresh_cookie_for_path(config, LEGACY_REFRESH_COOKIE_PATH)
}

fn clear_refresh_cookie_for_path(config: &AppConfig, path: &str) -> Cookie<'static> {
    let same_site = auth_cookie_same_site(config);
    let mut cookie = Cookie::build(REFRESH_COOKIE_NAME, "")
        .http_only(true)
        .path(path.to_owned())
        .same_site(same_site)
        .max_age(Duration::seconds(0));

    if config.should_use_secure_cookies() {
        cookie = cookie.secure(true);
    }

    cookie.finish()
}

/// Cap on refresh-cookie candidates examined per request: a legitimate
/// client carries at most a leftover legacy cookie beside the current
/// one, while an unbounded Cookie header is pure processing cost.
const MAX_REFRESH_COOKIES: usize = 8;

fn extract_refresh_cookies(req: &HttpRequest) -> Vec<String> {
    let mut tokens: Vec<String> = req
        .headers()
        .get_all(actix_web::http::header::COOKIE)
        .filter_map(|value| value.to_str().ok())
        .flat_map(|header| header.split(';'))
        .filter_map(|part| {
            part.trim()
                .strip_prefix(&format!("{}=", REFRESH_COOKIE_NAME))
                .map(str::to_owned)
        })
        .filter(|value| !value.is_empty())
        .collect();

    if tokens.len() > MAX_REFRESH_COOKIES {
        tracing::warn!(
            event = "auth.refresh_cookies_capped",
            candidate_count = tokens.len(),
            "too many refresh cookies presented; examining the first {MAX_REFRESH_COOKIES}"
        );
        tokens.truncate(MAX_REFRESH_COOKIES);
    }

    tokens
}

fn auth_cookie_same_site(config: &AppConfig) -> SameSite {
    match std::env::var("AUTH_COOKIE_SAME_SITE")
        .unwrap_or_else(|_| "lax".to_string())
        .to_ascii_lowercase()
        .as_str()
    {
        // Browsers reject SameSite=None cookies without Secure.
        // In local HTTP development, force Lax to keep session cookies working.
        "none" if !config.is_production_like() => SameSite::Lax,
        "none" => SameSite::None,
        "strict" => SameSite::Strict,
        _ => SameSite::Lax,
    }
}

// Helper trait extensions for User
pub trait UserExt {
    fn is_locked(&self, lockout_duration_secs: i64) -> bool;
    fn is_confirmed(&self) -> bool;
    fn is_otp_enabled(&self) -> bool;
}

impl UserExt for User {
    fn is_locked(&self, lockout_duration_secs: i64) -> bool {
        if let Some(locked_at) = self.locked_at {
            let now = OffsetDateTime::now_utc();
            let duration = now - locked_at;
            duration.whole_seconds() < lockout_duration_secs
        } else {
            false
        }
    }

    fn is_confirmed(&self) -> bool {
        self.confirmed_at.is_some()
    }

    fn is_otp_enabled(&self) -> bool {
        self.otp_enabled_at.is_some() && self.otp_secret.is_some()
    }
}

/// Why a user's account cannot hold an authenticated session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionBlockReason {
    /// Temporarily locked after repeated failed logins.
    Locked,
    /// Email address was never confirmed.
    Unconfirmed,
}

/// Pure gate shared by login, session, refresh and magic-link: decides
/// whether the account state allows issuing or keeping tokens.
///
/// Callers map the reason to their own error responses:
/// - login returns the GENERIC invalid-credentials error so account state
///   cannot be enumerated by probing;
/// - session/refresh use specific messages (`session_block_error`) —
///   reaching them requires a valid refresh-token cookie;
/// - magic-link keeps its historical BadRequest messages — verifying a
///   magic-link token already proves control of the mailbox.
fn session_block_reason(user: &User, config: &AppConfig) -> Option<SessionBlockReason> {
    if user.is_locked(config.account_lockout_duration_secs) {
        return Some(SessionBlockReason::Locked);
    }
    if !user.is_confirmed() {
        return Some(SessionBlockReason::Unconfirmed);
    }
    None
}

/// Map a block reason to the 401 used by the cookie-authenticated session
/// endpoints (session/refresh). Distinct messages are safe here because
/// reaching these endpoints requires a valid refresh-token cookie.
fn session_block_error(reason: SessionBlockReason) -> AppError {
    match reason {
        SessionBlockReason::Locked => AppError::Unauthorized(t!("auth.login.locked").into_owned()),
        SessionBlockReason::Unconfirmed => {
            AppError::Unauthorized(t!("auth.login.email_not_confirmed").into_owned())
        },
    }
}

/// Refuse a locked or unconfirmed account wherever a valid token is
/// presented outside the session endpoints (capabilities, profile), the
/// same rule login/session/refresh already enforce at issuance time.
pub(crate) fn ensure_account_active(user: &User, config: &AppConfig) -> AppResult<()> {
    match session_block_reason(user, config) {
        Some(reason) => Err(session_block_error(reason)),
        None => Ok(()),
    }
}

/// Bump the user's credential epoch and version in Redis, fail-closed.
///
/// Callers invoke this BEFORE applying the credential change in the
/// database: from the bump on, pre-change access tokens are rejected, so
/// there is no window in which the database has moved on but the marker
/// has not landed yet. If the bump itself fails, the caller must not apply
/// the change and report success.
pub(crate) async fn bump_credential_epoch(
    container: &AppContainer,
    user_id: &Uuid,
    event: &'static str,
) -> AppResult<()> {
    container
        .access_token_blacklist
        .set_credential_epoch(user_id, container.config.jwt_access_expiry_secs as u64)
        .await
        .map_err(|error| {
            tracing::error!(
                event,
                user_id = %user_id,
                error = %error,
                "Failed to invalidate access tokens after reuse detection"
            );
            AppError::Internal("Failed to invalidate the session".to_string())
        })
}

async fn ensure_access_token_issuance_allowed(
    container: &AppContainer,
    user_id: Uuid,
    req: &HttpRequest,
) -> AppResult<()> {
    let blacklisted = match request_bearer_token(req) {
        Some(token) => {
            container
                .access_token_blacklist
                .is_blacklisted(
                    &crate::repositories::access_token_blacklist::hash_token_for_blacklist(&token),
                )
                .await
        },
        None => Ok(false),
    };

    let epoch = match container
        .access_token_blacklist
        .credential_epoch(&user_id)
        .await
    {
        Ok(epoch) => epoch,
        Err(error) => {
            tracing::error!(
                event = "auth.epoch_unavailable",
                user_id = %user_id,
                error = %error,
                "Revocation status unavailable (Redis); failing closed"
            );
            return Err(AppError::Internal(
                "Failed to verify session revocation".to_string(),
            ));
        },
    };

    let revocation_answers = crate::middleware::token_revocation::RevocationAnswers {
        blacklisted,
        epoch: Ok(epoch),
    };

    // `is_token_revoked_by_epoch` uses `iat`; a newly minted token has the
    // current timestamp. The incoming Bearer check above remains defense in
    // depth because JwtAuth checks it independently when a token is present.
    let issued_at = OffsetDateTime::now_utc().unix_timestamp().max(0) as usize;
    match crate::middleware::token_revocation::decide_revocation(&revocation_answers, issued_at) {
        crate::middleware::token_revocation::RevocationOutcome::Valid => Ok(()),
        crate::middleware::token_revocation::RevocationOutcome::Revoked => Err(
            AppError::Unauthorized(t!("auth.validation.token_invalid").into_owned()),
        ),
        crate::middleware::token_revocation::RevocationOutcome::Indeterminate => Err(
            AppError::Internal("Failed to verify session revocation".to_string()),
        ),
    }
}

fn request_bearer_token(req: &HttpRequest) -> Option<String> {
    req.headers()
        .get(actix_web::http::header::AUTHORIZATION)
        .and_then(|header| header.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::to_string)
}

/// Revoke every refresh token of a user in the database.
async fn revoke_refresh_tokens(container: &AppContainer, user_id: &Uuid) -> AppResult<usize> {
    container
        .refresh_tokens
        .revoke_all_for_user(user_id)
        .await
        .map_err(AppError::Database)
}

/// Revoke every active session for a user:
/// - the credential-epoch marker is bumped in Redis first, so every access
///   token issued before this moment is rejected by the JWT middleware from
///   that instant on;
/// - refresh tokens are revoked in the database second.
///
/// The bump is fail-closed and its error message names this operation. The
/// Redis bump and the database revocation are still not one distributed
/// transaction, but ordering the bump first removes the window in which a
/// pre-change token keeps working after the change has been applied:
/// handlers that change a credential bump first, then write, then call
/// `revoke_refresh_tokens`. A token minted by a login racing the change can
/// still carry the new version; that residual is bounded by the in-flight
/// authentication itself.
async fn revoke_all_user_sessions(container: &AppContainer, user_id: &Uuid) -> AppResult<usize> {
    bump_credential_epoch(container, user_id, "auth.epoch_set_failed").await?;
    revoke_refresh_tokens(container, user_id).await
}

// =========================================================================
// MAGIC LINK (passwordless authentication)
// =========================================================================

/// POST /api/v1/auth/resend-confirmation
///
/// Re-issue the registration confirmation email for an unconfirmed
/// account. Always answers the same 200 body whether the address is
/// unknown, already confirmed, or actually resent, so the response
/// cannot enumerate registered addresses; only the account's own
/// mailbox ever sees the fresh link.
#[utoipa::path(
    post,
    path = "/api/v1/auth/resend-confirmation",
    tag = "auth",
    request_body = MagicLinkRequest,
    responses(
        (status = 200, description = "Confirmation email resent if applicable"),
        (status = 400, description = "Validation error"),
        (status = 429, description = "Too many requests")
    )
)]
#[post("/resend-confirmation")]
pub async fn resend_confirmation(
    req: HttpRequest,
    container: web::Data<AppContainer>,
    body: web::Json<MagicLinkRequest>,
) -> AppResult<HttpResponse> {
    body.validate()
        .map_err(|e| AppError::Validation(first_validation_error_message(&e)))?;

    let security = SecurityService::from_config(container.config.as_ref())?;
    let normalized_email = security.normalize_email(&body.email);
    let email_lookup = security.protect_email(&normalized_email)?;

    if let Ok(Some(user)) = container
        .users
        .find_by_email(&email_lookup.blind_index)
        .await
        && !user.is_confirmed()
    {
        let token = generate_random_token(48);
        let token_digest = hash_token(&token, &container.config.refresh_token_hash_salt);
        let _ = container
            .users
            .set_confirmation_token(&user.id, &token_digest, OffsetDateTime::now_utc())
            .await;

        let email_service = container.email_service.clone();
        let recipient = body.email.clone();
        let locale = crate::middleware::locale::RequestLocale::from_request(&req);
        crate::utils::background::spawn_background(async move {
            if let Err(error) = email_service
                .send_confirmation_email(&recipient, &token, &locale)
                .await
            {
                tracing::warn!("confirmation email resend skipped or failed: {}", error);
            }
        });
    }

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "message": t!("auth.register.success")
    })))
}

// Request DTO for sending a magic link.
#[derive(Debug, Deserialize, Validate, ToSchema)]
pub struct MagicLinkRequest {
    #[validate(
        email(message = "auth.validation.invalid_email"),
        length(max = 254, message = "auth.validation.email_too_long")
    )]
    pub email: String,
}

// Request DTO for verifying a magic link token.
#[derive(Debug, Deserialize, Validate, ToSchema)]
pub struct MagicLinkVerifyRequest {
    #[validate(length(min = 1, max = 512, message = "auth.validation.token_invalid"))]
    pub token: String,
    /// Optional TOTP code when two-factor authentication is enabled.
    #[validate(length(min = 6, max = 6, message = "auth.validation.otp_invalid"))]
    pub otp_code: Option<String>,
    /// Optional one-time backup code when two-factor authentication is enabled.
    #[validate(length(min = 8, max = 8, message = "auth.validation.backup_code_invalid"))]
    pub backup_code: Option<String>,
}

const MAGIC_LINK_EXPIRY_MINUTES: i64 = 15;

/// POST /api/v1/auth/magic-link
///
/// Request a passwordless magic link to be sent to the given email.
/// Always returns 200 to prevent email enumeration.
#[utoipa::path(
    post,
    path = "/api/v1/auth/magic-link",
    tag = "auth",
    request_body = MagicLinkRequest,
    responses(
        (status = 200, description = "Magic link sent (if email exists)"),
        (status = 400, description = "Validation error"),
        (status = 429, description = "Too many requests")
    )
)]
#[post("/magic-link")]
pub async fn request_magic_link(
    req: HttpRequest,
    container: web::Data<AppContainer>,
    body: web::Json<MagicLinkRequest>,
) -> AppResult<HttpResponse> {
    body.validate()
        .map_err(|e| AppError::Validation(first_validation_error_message(&e)))?;

    let security = SecurityService::from_config(container.config.as_ref())?;
    let normalized_email = security.normalize_email(&body.email);
    let email_lookup = security.protect_email(&normalized_email)?;
    let request_ip = extract_client_ip(&req, &container.config.trusted_proxies);
    let user_agent = request_user_agent(&req);

    // Generate a random token and its digest for storage.
    let token = generate_random_token(48);
    let token_digest = hash_token(&token, &container.config.refresh_token_hash_salt);
    let now = OffsetDateTime::now_utc();
    let expires_at = now + TimeDuration::minutes(MAGIC_LINK_EXPIRY_MINUTES);

    // Attempt to find user and create magic link token
    if let Ok(Some(user)) = container
        .users
        .find_by_email(&email_lookup.blind_index)
        .await
    {
        let ip_net: Option<ipnet::IpNet> = request_ip
            .map(|addr| addr.to_string())
            .and_then(|s| s.parse::<ipnet::IpNet>().ok());
        let new_token = NewMagicLinkToken::new(
            user.id,
            token_digest,
            ip_net,
            user_agent.clone(),
            expires_at,
        );
        // A fresh link supersedes every earlier unconsumed one: only the
        // newest email can sign in, so a leaked older link dies here.
        let _ = container
            .magic_link_tokens
            .delete_unconsumed_for_user(&user.id)
            .await;
        let _ = container.magic_link_tokens.create(&new_token).await;
    }

    // Always attempt to send email (will fail silently for non-existent users)
    // This ensures the same timing regardless of user existence.
    let email_service = container.email_service.clone();
    // Get locale from request for localized emails
    let locale = crate::middleware::locale::RequestLocale::from_request(&req);
    if let Err(error) = email_service
        .send_magic_link_email(&body.email, &token, &locale)
        .await
    {
        tracing::debug!("magic link email delivery skipped or failed: {}", error);
    }

    tracing::info!(
        event = "auth.magic_link.requested",
        email_fingerprint = %fingerprint_value(&email_lookup.blind_index),
        "magic link requested"
    );

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "message": t!("auth.magic_link.sent")
    })))
}

/// POST /api/v1/auth/magic-link/verify
///
/// Verify a magic link token and issue a session (access + refresh tokens).
#[utoipa::path(
    post,
    path = "/api/v1/auth/magic-link/verify",
    tag = "auth",
    request_body = MagicLinkVerifyRequest,
    responses(
        (status = 200, description = "Session issued", body = AuthResponse),
        (status = 400, description = "Invalid or expired token"),
        (status = 401, description = "Token invalid or already used"),
        (status = 429, description = "Too many requests")
    )
)]
#[post("/magic-link/verify")]
pub async fn verify_magic_link(
    req: HttpRequest,
    container: web::Data<AppContainer>,
    body: web::Json<MagicLinkVerifyRequest>,
) -> AppResult<HttpResponse> {
    body.validate()
        .map_err(|e| AppError::Validation(first_validation_error_message(&e)))?;

    let token_digest = hash_token(&body.token, &container.config.refresh_token_hash_salt);
    let request_ip = extract_client_ip(&req, &container.config.trusted_proxies);
    let user_agent = request_user_agent(&req);

    // Find the magic link token by digest
    let magic_token = match container
        .magic_link_tokens
        .find_by_digest(&token_digest)
        .await
    {
        Ok(Some(t)) => t,
        Ok(None) => {
            tracing::warn!(
                event = "auth.magic_link.verify.invalid",
                "magic link verification failed: token not found"
            );
            return Err(AppError::Unauthorized(
                t!("auth.magic_link.invalid").into_owned(),
            ));
        },
        Err(e) => return Err(AppError::Database(e)),
    };

    // Check expiry
    if magic_token.expires_at <= OffsetDateTime::now_utc() {
        tracing::warn!(
            event = "auth.magic_link.verify.expired",
            user_id = %magic_token.user_id,
            "magic link verification failed: token expired"
        );
        return Err(AppError::Unauthorized(
            t!("auth.magic_link.expired").into_owned(),
        ));
    }

    // Check if already consumed
    if magic_token.consumed_at.is_some() {
        tracing::warn!(
            event = "auth.magic_link.verify.consumed",
            user_id = %magic_token.user_id,
            "magic link verification failed: token already used"
        );
        return Err(AppError::Unauthorized(
            t!("auth.magic_link.already_used").into_owned(),
        ));
    }

    // Fetch user
    let user = container
        .users
        .find(&magic_token.user_id)
        .await
        .map_err(AppError::Database)?;

    // Check account state (locked / unconfirmed). A valid magic-link token
    // proves mailbox control, so specific messages are safe here.
    if let Some(reason) = session_block_reason(&user, container.config.as_ref()) {
        return Err(match reason {
            SessionBlockReason::Locked => {
                AppError::BadRequest(t!("auth.login.locked").into_owned())
            },
            SessionBlockReason::Unconfirmed => {
                AppError::BadRequest(t!("auth.login.email_not_confirmed").into_owned())
            },
        });
    }

    let second_factor = verify_second_factor(
        container.as_ref(),
        &user,
        body.otp_code.as_deref(),
        body.backup_code.as_deref(),
        request_ip.map(|ip| ip.to_string()),
        user_agent.as_deref(),
    )
    .await?;

    if second_factor == SecondFactorCheck::Required {
        return Ok(HttpResponse::Ok().json(serde_json::json!({
            "requires_otp": true,
            "message": t!("auth.2fa.setup_required")
        })));
    }

    // Mark token as consumed. The claim filters on `consumed_at IS NULL`, so the
    // affected-row count is the race verdict: zero rows means a concurrent
    // verification issued the session first, and this request must stop here
    // instead of minting a second one. It happens only after every required
    // check, including second-factor verification, has succeeded.
    let claimed_rows = container
        .magic_link_tokens
        .mark_consumed(&magic_token.id)
        .await
        .map_err(AppError::Database)?;
    if claimed_rows == 0 {
        tracing::warn!(
            event = "auth.magic_link.verify.consumed",
            user_id = %magic_token.user_id,
            "magic link verification failed: token consumed concurrently"
        );
        return Err(AppError::Unauthorized(
            t!("auth.magic_link.already_used").into_owned(),
        ));
    }

    // A magic-link login supersedes earlier sessions like a password
    // login does: revoke them before issuing the new pair.
    revoke_all_user_sessions(container.as_ref(), &user.id).await?;

    // Fetch profile
    let profile = container
        .profiles
        .find_by_user_id(&user.id)
        .await
        .map_err(AppError::Database)?
        .ok_or(AppError::Internal(
            t!("users.profile_not_found").into_owned(),
        ))?;

    // The roles feed the response payload, the role of the issued token
    // follows the effective permissions (see login note above).
    let roles = get_cached_user_roles(&container, &user.id).await?;
    let ability = user_ability(container.as_ref(), user.id).await?;

    // Generate tokens (same as login)
    let access_token =
        issue_access_token(container.as_ref(), user.id, profile.id, &ability).await?;

    let (new_refresh, refresh_token_plain) = build_refresh_token(container.as_ref(), user.id, &req);
    let ip = peer_ip(&req);

    container
        .refresh_tokens
        .create(&new_refresh)
        .await
        .map_err(AppError::Database)?;

    // Record successful login
    container
        .users
        .record_successful_login(&user.id, ip)
        .await
        .map_err(AppError::Database)?;

    tracing::info!(
        event = "auth.magic_link.verify.success",
        user_id = %user.id,
        ip = request_ip.map(|ip| ip.to_string()).as_deref().unwrap_or("unknown"),
        user_agent = user_agent.as_deref().unwrap_or("unknown"),
        "magic link verification success"
    );

    let mut response = HttpResponse::Ok();
    response.cookie(build_refresh_cookie(
        container.config.as_ref(),
        &refresh_token_plain,
    ));
    response.cookie(clear_legacy_refresh_cookie(container.config.as_ref()));

    Ok(response.json(AuthResponse {
        access_token,
        token_type: "Bearer",
        expires_in: container.config.jwt_access_expiry_secs,
        user: build_user_info(
            container.config.as_ref(),
            &user,
            profile.id,
            roles,
            ability.permissions().can.into_iter().collect(),
        )?,
    }))
}

/// Register all auth routes (relative paths — mounted under `/auth` scope by `router.rs`).
pub fn config(cfg: &mut web::ServiceConfig) {
    cfg.service(login)
        .service(register)
        .service(resend_confirmation)
        .service(recover_password)
        .service(forgot_password)
        .service(reset_password)
        .service(confirm)
        .service(request_magic_link)
        .service(verify_magic_link)
        .service(me)
        .service(session)
        .service(session_trailing)
        .service(refresh)
        .service(logout)
        .service(setup_2fa)
        .service(enable_2fa)
        .service(disable_2fa)
        .service(change_password);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use actix_web::{App, test, web};
    use serde_json::json;

    use super::*;
    use crate::models::magic_link_token::MagicLinkToken;
    use crate::models::profile::Profile;
    use crate::models::refresh_token::RefreshToken;
    use crate::models::role::ROLE_VIEWER;
    use crate::models::user::User;
    use crate::repositories::magic_link_token_repository::MockIMagicLinkTokenRepository;
    use crate::repositories::mocks::{mock_app_config, mock_container};
    use crate::repositories::profiles_repository::MockIProfileRepository;
    use crate::repositories::refresh_tokens_repository::{
        MockIRefreshTokenRepository, RotationOutcome,
    };
    use crate::repositories::traits::users_trait::RoleGrantRow;
    use crate::repositories::users_repository::MockIUserRepository;
    use crate::security::SecurityService;

    pub(super) fn test_user(email: &str) -> User {
        let security = SecurityService::from_config(&mock_app_config()).unwrap();
        let protected_email = security.protect_email(email).unwrap();

        let now = OffsetDateTime::now_utc();
        User {
            id: Uuid::new_v4(),
            email_blind_index: protected_email.blind_index,
            email_encrypted: protected_email.encrypted,
            encrypted_password: hash_password("CorrectPassword1", &mock_app_config()).unwrap(),
            reset_password_token_digest: None,
            reset_password_sent_at: None,
            remember_created_at: None,
            sign_in_count: 0,
            current_sign_in_at: None,
            last_sign_in_at: None,
            current_sign_in_ip: None,
            last_sign_in_ip: None,
            confirmation_token_digest: None,
            confirmed_at: Some(now),
            confirmation_sent_at: None,
            unconfirmed_email_blind_index: None,
            unconfirmed_email_encrypted: None,
            failed_attempts: 0,
            unlock_token_digest: None,
            locked_at: None,
            otp_secret: None,
            otp_enabled_at: None,
            otp_backup_codes: None,
            otp_key_version: 1,
            encryption_key_version: 1,
            created_at: now,
            updated_at: now,
        }
    }

    pub(super) fn test_profile(user_id: Uuid) -> Profile {
        let now = OffsetDateTime::now_utc();
        Profile {
            id: Uuid::new_v4(),
            user_id,
            first_name: None,
            last_name: None,
            full_name: None,
            nickname: None,
            bio: None,
            avatar: None,
            birthday: None,
            cpf_encrypted: None,
            cpf_blind_index: None,
            phone_encrypted: None,
            phone_blind_index: None,
            whatsapp_encrypted: None,
            whatsapp_blind_index: None,
            status: true,
            social_network: json!({}),
            encryption_key_version: 1,
            created_at: now,
            updated_at: now,
        }
    }

    #[actix_web::test]
    async fn session_block_reason_detects_locked_account() {
        let config = mock_app_config();
        let mut user = test_user("locked@example.com");
        user.locked_at = Some(OffsetDateTime::now_utc());

        assert_eq!(
            session_block_reason(&user, &config),
            Some(SessionBlockReason::Locked)
        );
    }

    #[actix_web::test]
    async fn session_block_reason_detects_unconfirmed_account() {
        let config = mock_app_config();
        let mut user = test_user("unconfirmed@example.com");
        user.confirmed_at = None;

        assert_eq!(
            session_block_reason(&user, &config),
            Some(SessionBlockReason::Unconfirmed)
        );
    }

    #[actix_web::test]
    async fn session_block_reason_none_for_active_account() {
        let config = mock_app_config();
        let user = test_user("active@example.com");

        assert_eq!(session_block_reason(&user, &config), None);
    }

    #[actix_web::test]
    async fn session_block_reason_ignores_expired_lock() {
        let config = mock_app_config();
        let mut user = test_user("stale-lock@example.com");
        let stale = OffsetDateTime::now_utc()
            - TimeDuration::seconds(config.account_lockout_duration_secs + 60);
        user.locked_at = Some(stale);

        assert_eq!(session_block_reason(&user, &config), None);
    }

    #[actix_web::test]
    async fn test_login_user_not_found() {
        let mut mock_users = MockIUserRepository::new();

        mock_users
            .expect_find_by_email()
            .withf(|blind_index| blind_index.len() == 32)
            .times(1)
            .returning(|_| Ok(None));

        // The unknown-address path performs no other repository call: it used
        // to count the whole users table to log a total.

        let mut container = mock_container();
        container.users = Arc::new(mock_users);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(login),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/login")
            .set_json(json!({
                "email": "nonexistent@example.com",
                "password": "Password123"
            }))
            .to_request();

        let resp = test::call_service(&app, req).await;

        // Ensure that a non-existing user gets a 401 Unauthorized
        assert_eq!(resp.status(), actix_web::http::StatusCode::UNAUTHORIZED);
    }

    #[actix_web::test]
    async fn test_login_invalid_password() {
        let mut mock_users = MockIUserRepository::new();

        mock_users
            .expect_find_by_email()
            .withf(|blind_index| blind_index.len() == 32)
            .times(1)
            .returning(|_| Ok(Some(test_user("user@example.com"))));

        mock_users
            .expect_record_failed_login()
            .times(1)
            .returning(|_, _, _| Ok(1));
        mock_users
            .expect_find()
            .times(1)
            .returning(|_| Ok(test_user("user@example.com")));

        let mut container = mock_container();
        container.users = Arc::new(mock_users);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(login),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/login")
            .set_json(json!({
                "email": "user@example.com",
                "password": "WrongPassword2"
            }))
            .to_request();

        let resp = test::call_service(&app, req).await;

        // Ensure invalid password gets 401
        assert_eq!(resp.status(), actix_web::http::StatusCode::UNAUTHORIZED);
    }

    #[actix_web::test]
    async fn test_login_invalid_otp_records_a_failed_login() {
        // The second factor is the only throttle-free half of the credential
        // check: the password path records every failure, so the OTP path must
        // count too, or ten wrong codes never lock the account.
        let mut user = test_user("otp-user@example.com");
        user.otp_secret = Some("JBSWY3DPEHPK3PXP".to_string());
        user.otp_enabled_at = Some(OffsetDateTime::now_utc());

        let mut mock_users = MockIUserRepository::new();
        let found_user = user.clone();
        mock_users
            .expect_find_by_email()
            .times(1)
            .returning(move |_| Ok(Some(user.clone())));
        mock_users
            .expect_record_failed_login()
            .times(1)
            .returning(|_, _, _| Ok(1));
        mock_users
            .expect_find()
            .times(1)
            .returning(move |_| Ok(found_user.clone()));

        let mut container = mock_container();
        container.users = Arc::new(mock_users);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(login),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/login")
            .set_json(json!({
                "email": "otp-user@example.com",
                "password": "CorrectPassword1",
                "otp_code": "000000"
            }))
            .to_request();

        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            actix_web::http::StatusCode::UNAUTHORIZED,
            "an invalid OTP is refused"
        );
    }

    #[actix_web::test]
    async fn test_login_invalid_backup_code_records_a_failed_login() {
        let mut user = test_user("backup-user@example.com");
        user.otp_secret = Some("JBSWY3DPEHPK3PXP".to_string());
        user.otp_enabled_at = Some(OffsetDateTime::now_utc());
        user.otp_backup_codes = Some(vec![Some(
            hash_password("12345678", &mock_app_config()).unwrap(),
        )]);

        let mut mock_users = MockIUserRepository::new();
        let found_user = user.clone();
        mock_users
            .expect_find_by_email()
            .times(1)
            .returning(move |_| Ok(Some(user.clone())));
        mock_users
            .expect_record_failed_login()
            .times(1)
            .returning(|_, _, _| Ok(1));
        mock_users
            .expect_find()
            .times(1)
            .returning(move |_| Ok(found_user.clone()));

        let mut container = mock_container();
        container.users = Arc::new(mock_users);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(login),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/login")
            .set_json(json!({
                "email": "backup-user@example.com",
                "password": "CorrectPassword1",
                "backup_code": "87654321"
            }))
            .to_request();

        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            actix_web::http::StatusCode::UNAUTHORIZED,
            "an invalid backup code is refused"
        );
    }

    #[actix_web::test]
    async fn verify_magic_link_requires_second_factor_when_otp_enabled() {
        let mut user = test_user("magic-link-otp@example.com");
        let user_id = user.id;
        user.otp_secret = Some("JBSWY3DPEHPK3PXP".to_string());
        user.otp_enabled_at = Some(OffsetDateTime::now_utc());

        let mut mock_users = MockIUserRepository::new();
        mock_users
            .expect_find()
            .times(1)
            .returning(move |_| Ok(user.clone()));
        mock_users.expect_record_successful_login().times(0);
        mock_users.expect_get_user_roles().times(0);
        mock_users.expect_get_user_grants().times(0);

        let mut mock_magic_links = MockIMagicLinkTokenRepository::new();
        mock_magic_links
            .expect_find_by_digest()
            .times(1)
            .returning(move |_| {
                Ok(Some(MagicLinkToken {
                    id: Uuid::new_v4(),
                    user_id,
                    token_digest: "digest".to_string(),
                    request_ip: None,
                    user_agent: None,
                    expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
                    consumed_at: None,
                    created_at: OffsetDateTime::now_utc(),
                }))
            });
        mock_magic_links
            .expect_mark_consumed()
            .times(0)
            .returning(|_| Ok(1));

        let mut mock_refresh_tokens = MockIRefreshTokenRepository::new();
        mock_refresh_tokens.expect_create().times(0);

        let mut mock_profiles = MockIProfileRepository::new();
        mock_profiles.expect_find_by_user_id().times(0);

        let mut container = mock_container();
        container.users = Arc::new(mock_users);
        container.profiles = Arc::new(mock_profiles);
        container.magic_link_tokens = Arc::new(mock_magic_links);
        container.refresh_tokens = Arc::new(mock_refresh_tokens);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(verify_magic_link),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/magic-link/verify")
            .set_json(json!({ "token": "a".repeat(48) }))
            .to_request();

        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["requires_otp"], true, "response body: {body}");
    }

    #[actix_web::test]
    async fn verify_magic_link_accepts_valid_backup_code_and_consumes_magic_token() {
        let mut user = test_user("magic-link-backup@example.com");
        let user_id = user.id;
        user.otp_secret = Some("JBSWY3DPEHPK3PXP".to_string());
        user.otp_enabled_at = Some(OffsetDateTime::now_utc());
        user.otp_backup_codes = Some(vec![Some(
            hash_password("12345678", &mock_app_config()).unwrap(),
        )]);

        let profile = test_profile(user_id);

        let mut mock_users = MockIUserRepository::new();
        mock_users
            .expect_find()
            .times(1)
            .returning(move |_| Ok(user.clone()));
        mock_users
            .expect_consume_backup_code()
            .times(1)
            .withf(|_, _expected, updated| updated.first().is_some_and(Option::is_none))
            .returning(|_, _, _| Ok(1));
        mock_users
            .expect_record_successful_login()
            .times(1)
            .returning(|_, _| Ok(1));
        mock_users
            .expect_get_user_roles()
            .times(1)
            .returning(|_| Ok(Vec::new()));
        mock_users
            .expect_get_user_grants()
            .times(1)
            .returning(|_, _| Ok(Vec::new()));

        let mut mock_profiles = MockIProfileRepository::new();
        mock_profiles
            .expect_find_by_user_id()
            .times(1)
            .returning(move |_| Ok(Some(profile.clone())));

        let mut mock_magic_links = MockIMagicLinkTokenRepository::new();
        mock_magic_links
            .expect_find_by_digest()
            .times(1)
            .returning(move |_| {
                Ok(Some(MagicLinkToken {
                    id: Uuid::new_v4(),
                    user_id,
                    token_digest: "digest".to_string(),
                    request_ip: None,
                    user_agent: None,
                    expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
                    consumed_at: None,
                    created_at: OffsetDateTime::now_utc(),
                }))
            });
        mock_magic_links
            .expect_mark_consumed()
            .times(1)
            .returning(|_| Ok(1));

        let mut mock_refresh_tokens = MockIRefreshTokenRepository::new();
        mock_refresh_tokens
            .expect_revoke_all_for_user()
            .times(1)
            .returning(|_| Ok(0));
        mock_refresh_tokens
            .expect_create()
            .times(1)
            .returning(move |_| {
                Ok(RefreshToken {
                    id: Uuid::new_v4(),
                    user_id,
                    token_hash: "hash".to_string(),
                    device_info: None,
                    ip_address: None,
                    expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
                    revoked_at: None,
                    created_at: OffsetDateTime::now_utc(),
                    updated_at: OffsetDateTime::now_utc(),
                })
            });

        let mut container = mock_container();
        container.users = Arc::new(mock_users);
        container.profiles = Arc::new(mock_profiles);
        container.magic_link_tokens = Arc::new(mock_magic_links);
        container.refresh_tokens = Arc::new(mock_refresh_tokens);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(verify_magic_link),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/magic-link/verify")
            .set_json(json!({ "token": "a".repeat(48), "backup_code": "12345678" }))
            .to_request();

        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert!(body["access_token"].is_string(), "response body: {body}");
        assert_eq!(body["requires_otp"], serde_json::Value::Null);
    }

    #[actix_web::test]
    async fn test_verify_magic_link_rejects_a_token_consumed_concurrently() {
        // The single-use guarantee is atomic, not advisory: two concurrent
        // verifications of the same token both read `consumed_at: null` and
        // both consume. The write therefore claims the row
        // (`WHERE consumed_at IS NULL`), and a claim that returns zero rows
        // means the session was issued by the other request already.
        let user = test_user("magic-link@example.com");
        let user_id = user.id;
        let now = OffsetDateTime::now_utc();

        let mut mock_magic_links = MockIMagicLinkTokenRepository::new();
        mock_magic_links
            .expect_find_by_digest()
            .times(1)
            .returning(move |_| {
                Ok(Some(MagicLinkToken {
                    id: Uuid::new_v4(),
                    user_id,
                    token_digest: "digest".to_string(),
                    request_ip: None,
                    user_agent: None,
                    expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
                    consumed_at: None,
                    created_at: OffsetDateTime::now_utc(),
                }))
            });
        // The concurrent request claimed the row first: zero rows affected.
        mock_magic_links
            .expect_mark_consumed()
            .times(1)
            .returning(|_| Ok(0));

        let mut mock_users = MockIUserRepository::new();
        mock_users
            .expect_find()
            .times(1)
            .returning(move |_| Ok(user.clone()));

        let mut container = mock_container();
        container.magic_link_tokens = Arc::new(mock_magic_links);
        container.users = Arc::new(mock_users);
        // No profile or refresh-token repository is expected to be touched:
        // a rejected replay must not reach session creation.

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(verify_magic_link),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/magic-link/verify")
            .set_json(json!({ "token": "a".repeat(48) }))
            .to_request();

        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            actix_web::http::StatusCode::UNAUTHORIZED,
            "a concurrently consumed token must be refused"
        );
        let _ = now;
    }

    #[actix_web::test]
    async fn login_sets_http_only_refresh_cookie_and_hides_token_from_json() {
        let user = test_user("user@example.com");
        let profile = test_profile(user.id);

        let mut mock_users = MockIUserRepository::new();
        mock_users
            .expect_find_by_email()
            .times(1)
            .returning(move |_| Ok(Some(user.clone())));
        mock_users
            .expect_record_successful_login()
            .times(1)
            .returning(|_, _| Ok(1));
        mock_users
            .expect_get_user_roles()
            .times(1)
            .returning(|_| Ok(vec!["fan".to_string()]));
        mock_users
            .expect_get_user_grants()
            .times(1)
            .returning(|_, _| Ok(Vec::new()));

        let mut mock_profiles = MockIProfileRepository::new();
        mock_profiles
            .expect_find_by_user_id()
            .times(1)
            .returning(move |_| Ok(Some(profile.clone())));

        let mut mock_refresh_tokens = MockIRefreshTokenRepository::new();
        mock_refresh_tokens
            .expect_revoke_all_for_user()
            .times(1)
            .returning(|_| Ok(0));
        mock_refresh_tokens.expect_create().times(1).returning(|_| {
            Ok(RefreshToken {
                id: Uuid::new_v4(),
                user_id: Uuid::new_v4(),
                token_hash: "hash".to_string(),
                device_info: None,
                ip_address: None,
                expires_at: OffsetDateTime::now_utc(),
                revoked_at: None,
                created_at: OffsetDateTime::now_utc(),
                updated_at: OffsetDateTime::now_utc(),
            })
        });

        let mut container = mock_container();
        container.users = Arc::new(mock_users);
        container.profiles = Arc::new(mock_profiles);
        container.refresh_tokens = Arc::new(mock_refresh_tokens);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(login),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/login")
            .insert_header(("User-Agent", "test-agent"))
            .set_json(json!({
                "email": "user@example.com",
                "password": "CorrectPassword1"
            }))
            .to_request();

        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

        let set_cookie = resp
            .headers()
            .get(actix_web::http::header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        assert!(set_cookie.contains("refresh_token="));
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("Path=/"));

        let body: serde_json::Value = test::read_body_json(resp).await;
        assert!(body.get("refresh_token").is_none());
        assert!(body.get("access_token").is_some());
    }

    #[actix_web::test]
    async fn login_derives_the_role_claim_from_the_effective_permissions() {
        let user = test_user("user@example.com");
        let profile = test_profile(user.id);
        let jwt_secret = mock_app_config().jwt_secret.clone();

        let mut mock_users = MockIUserRepository::new();
        mock_users
            .expect_find_by_email()
            .times(1)
            .returning(move |_| Ok(Some(user.clone())));
        mock_users
            .expect_record_successful_login()
            .times(1)
            .returning(|_, _| Ok(1));
        mock_users
            .expect_get_user_roles()
            .times(1)
            .returning(|_| Ok(vec!["admin".to_string()]));
        mock_users
            .expect_get_user_grants()
            .times(1)
            .returning(|_, _| {
                Ok(vec![RoleGrantRow {
                    role_name: "admin".to_string(),
                    resource_type: None,
                    resource_id: None,
                    permission_code: Some("users:read".to_string()),
                    effect: Some(0),
                }])
            });

        let mut mock_profiles = MockIProfileRepository::new();
        mock_profiles
            .expect_find_by_user_id()
            .times(1)
            .returning(move |_| Ok(Some(profile.clone())));

        let mut mock_refresh_tokens = MockIRefreshTokenRepository::new();
        mock_refresh_tokens
            .expect_revoke_all_for_user()
            .times(1)
            .returning(|_| Ok(0));
        mock_refresh_tokens.expect_create().times(1).returning(|_| {
            Ok(RefreshToken {
                id: Uuid::new_v4(),
                user_id: Uuid::new_v4(),
                token_hash: "hash".to_string(),
                device_info: None,
                ip_address: None,
                expires_at: OffsetDateTime::now_utc(),
                revoked_at: None,
                created_at: OffsetDateTime::now_utc(),
                updated_at: OffsetDateTime::now_utc(),
            })
        });

        let mut container = mock_container();
        container.users = Arc::new(mock_users);
        container.profiles = Arc::new(mock_profiles);
        container.refresh_tokens = Arc::new(mock_refresh_tokens);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(login),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/login")
            .insert_header(("User-Agent", "test-agent"))
            .set_json(json!({
                "email": "user@example.com",
                "password": "CorrectPassword1"
            }))
            .to_request();

        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

        let body: serde_json::Value = test::read_body_json(resp).await;
        let access_token = body
            .get("access_token")
            .and_then(|value| value.as_str())
            .expect("access token");
        let claims = crate::middleware::auth::verify_token(
            access_token,
            &jwt_secret,
            crate::middleware::auth::DEFAULT_TOKEN_AUDIENCE,
        )
        .expect("valid access token");

        assert_eq!(
            claims.role,
            ROLE_VIEWER.as_i32(),
            "the role name must not raise the role: the grants only allow reading"
        );
    }

    fn test_role(name: &str) -> crate::models::role::Role {
        let now = OffsetDateTime::now_utc();
        crate::models::role::Role {
            id: Uuid::new_v4(),
            name: name.to_string(),
            resource_type: None,
            resource_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[actix_web::test]
    async fn register_creates_the_account_through_the_repository() {
        let mut mock_users = MockIUserRepository::new();
        mock_users
            .expect_find_assignable_roles_by_name()
            .times(1)
            .returning(|_| Ok(vec![test_role("customer")]));
        mock_users
            .expect_create_account()
            .times(1)
            .returning(|_, _, _| Ok(test_user("new@example.com")));

        let mut mock_audit =
            crate::repositories::audit_logs_repository::MockIAuditLogRepository::new();
        // The audit is best effort: a failing insert must not undo the registration.
        mock_audit
            .expect_create()
            .times(1)
            .returning(|_| Err(diesel::result::Error::RollbackTransaction));

        let mut container = mock_container();
        container.users = Arc::new(mock_users);
        container.domain_audit_logs = Arc::new(mock_audit);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(register),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/register")
            .set_json(json!({
                "email": "new@example.com",
                "password": "StrongPass123!",
                "password_confirmation": "StrongPass123!"
            }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::CREATED);
    }

    #[actix_web::test]
    async fn register_answers_a_duplicate_email_like_success() {
        let mut mock_users = MockIUserRepository::new();
        mock_users
            .expect_find_assignable_roles_by_name()
            .times(1)
            .returning(|_| Ok(vec![test_role("customer")]));
        mock_users
            .expect_create_account()
            .times(1)
            .returning(|_, _, _| {
                Err(diesel::result::Error::DatabaseError(
                    diesel::result::DatabaseErrorKind::UniqueViolation,
                    Box::new("duplicate key value violates unique constraint".to_string()),
                ))
            });

        let mut mock_audit =
            crate::repositories::audit_logs_repository::MockIAuditLogRepository::new();
        mock_audit.expect_create().times(0);

        let mut container = mock_container();
        container.users = Arc::new(mock_users);
        container.domain_audit_logs = Arc::new(mock_audit);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(register),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/register")
            .set_json(json!({
                "email": "duplicate@example.com",
                "password": "StrongPass123!",
                "password_confirmation": "StrongPass123!"
            }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        // Anti-enumeration: a duplicate answers exactly like a success.
        assert_eq!(resp.status(), actix_web::http::StatusCode::CREATED);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert!(
            body["user_id"].is_string(),
            "same shape as a success: {body}"
        );
    }

    #[actix_web::test]
    async fn login_rehashes_through_the_repository_when_the_hash_is_outdated() {
        // A hash produced with cheaper Argon2id parameters than the configured
        // ones: verification still succeeds, but `needs_rehash` is true.
        let mut outdated_config = mock_app_config();
        outdated_config.argon2_m_cost = 8192;
        outdated_config.argon2_t_cost = 1;
        outdated_config.argon2_p_cost = 1;

        let mut user = test_user("rehash@example.com");
        user.encrypted_password =
            hash_password("CorrectPassword1", &outdated_config).expect("Failed to hash");
        let profile = test_profile(user.id);

        let mut mock_users = MockIUserRepository::new();
        mock_users
            .expect_find_by_email()
            .times(1)
            .returning(move |_| Ok(Some(user.clone())));
        mock_users
            .expect_rehash_password_and_record_login()
            .times(1)
            .returning(|_, _, _| Ok(()));
        mock_users
            .expect_get_user_roles()
            .times(1)
            .returning(|_| Ok(vec!["fan".to_string()]));
        mock_users
            .expect_get_user_grants()
            .times(1)
            .returning(|_, _| Ok(Vec::new()));

        let mut mock_profiles = MockIProfileRepository::new();
        mock_profiles
            .expect_find_by_user_id()
            .times(1)
            .returning(move |_| Ok(Some(profile.clone())));

        let mut mock_refresh_tokens = MockIRefreshTokenRepository::new();
        mock_refresh_tokens
            .expect_revoke_all_for_user()
            .times(1)
            .returning(|_| Ok(0));
        mock_refresh_tokens.expect_create().times(1).returning(|_| {
            Ok(RefreshToken {
                id: Uuid::new_v4(),
                user_id: Uuid::new_v4(),
                token_hash: "hash".to_string(),
                device_info: None,
                ip_address: None,
                expires_at: OffsetDateTime::now_utc(),
                revoked_at: None,
                created_at: OffsetDateTime::now_utc(),
                updated_at: OffsetDateTime::now_utc(),
            })
        });

        let mut container = mock_container();
        container.users = Arc::new(mock_users);
        container.profiles = Arc::new(mock_profiles);
        container.refresh_tokens = Arc::new(mock_refresh_tokens);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(login),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/login")
            .set_json(json!({
                "email": "rehash@example.com",
                "password": "CorrectPassword1"
            }))
            .to_request();

        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    }

    #[actix_web::test]
    async fn refresh_rejects_requests_without_refresh_cookie() {
        let container = mock_container();

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(refresh),
        )
        .await;

        let req = test::TestRequest::post().uri("/refresh").to_request();
        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::UNAUTHORIZED);
    }

    #[actix_web::test]
    async fn session_rejects_requests_without_refresh_cookie() {
        let container = mock_container();

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(session),
        )
        .await;

        let req = test::TestRequest::get().uri("/session").to_request();
        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::UNAUTHORIZED);
    }

    #[actix_web::test]
    async fn session_rotates_refresh_and_returns_user() {
        let refresh_token_plain = "plain-refresh-token";
        let user = test_user("user@example.com");
        let profile = test_profile(user.id);
        let user_for_find = user.clone();
        let refresh_user_id = user.id;

        let mut mock_users = MockIUserRepository::new();
        mock_users
            .expect_find()
            .times(1)
            .returning(move |_| Ok(user_for_find.clone()));
        mock_users
            .expect_get_user_roles()
            .times(1)
            .returning(|_| Ok(vec!["fan".to_string()]));
        mock_users
            .expect_get_user_grants()
            .times(1)
            .returning(|_, _| Ok(Vec::new()));

        let mut mock_profiles = MockIProfileRepository::new();
        mock_profiles
            .expect_find_by_user_id()
            .times(1)
            .returning(move |_| Ok(Some(profile.clone())));

        let mut mock_refresh_tokens = MockIRefreshTokenRepository::new();
        mock_refresh_tokens
            .expect_rotate_token()
            .times(1)
            .returning(move |_, _, _| {
                Ok(RotationOutcome::Rotated {
                    token: RefreshToken {
                        id: Uuid::new_v4(),
                        user_id: refresh_user_id,
                        token_hash: "hash".to_string(),
                        device_info: Some("test-agent".to_string()),
                        ip_address: None,
                        expires_at: OffsetDateTime::now_utc() + TimeDuration::days(1),
                        revoked_at: None,
                        created_at: OffsetDateTime::now_utc(),
                        updated_at: OffsetDateTime::now_utc(),
                    },
                    plaintext: "rotated-refresh-token".to_string(),
                })
            });

        let mut container = mock_container();
        container.users = Arc::new(mock_users);
        container.profiles = Arc::new(mock_profiles);
        container.refresh_tokens = Arc::new(mock_refresh_tokens);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(session),
        )
        .await;

        let req = test::TestRequest::get()
            .uri("/session")
            .cookie(Cookie::new(REFRESH_COOKIE_NAME, refresh_token_plain))
            .to_request();
        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
        let cookies: Vec<String> = resp
            .headers()
            .get_all(actix_web::http::header::SET_COOKIE)
            .filter_map(|value| value.to_str().ok())
            .map(str::to_string)
            .collect();
        assert!(
            cookies
                .iter()
                .any(|value| value.contains("refresh_token=rotated-refresh-token")),
            "session must set the rotated refresh cookie: {cookies:?}"
        );

        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(
            body.get("user")
                .and_then(|u| u.get("email"))
                .and_then(|v| v.as_str()),
            Some("user@example.com")
        );
        assert!(body.get("access_token").is_some());
        assert_eq!(
            body.get("token_type").and_then(|v| v.as_str()),
            Some("Bearer")
        );
    }

    #[actix_web::test]
    async fn refresh_accepts_valid_cookie_when_legacy_cookie_is_also_present() {
        let valid_refresh_token = "valid-refresh-token";
        let invalid_refresh_token = "invalid-refresh-token";
        let user = test_user("user@example.com");
        let user_for_find = user.clone();
        let profile = test_profile(user.id);
        let refresh_user_id = user.id;

        let mut mock_users = MockIUserRepository::new();
        mock_users
            .expect_find()
            .times(1)
            .returning(move |_| Ok(user_for_find.clone()));
        mock_users
            .expect_get_user_grants()
            .times(1)
            .returning(|_, _| Ok(Vec::new()));

        let mut mock_profiles = MockIProfileRepository::new();
        mock_profiles
            .expect_find_by_user_id()
            .times(1)
            .returning(move |_| Ok(Some(profile.clone())));

        let mut mock_refresh_tokens = MockIRefreshTokenRepository::new();

        // Mock rotate_token for the valid token (first invalid token will be skipped by rotate_token returning None)
        let rotated_token = RefreshToken {
            id: Uuid::new_v4(),
            user_id: refresh_user_id,
            token_hash: "new-hash".to_string(),
            device_info: Some("test-agent".to_string()),
            ip_address: None,
            expires_at: OffsetDateTime::now_utc() + TimeDuration::days(1),
            revoked_at: None,
            created_at: OffsetDateTime::now_utc(),
            updated_at: OffsetDateTime::now_utc(),
        };

        mock_refresh_tokens
            .expect_rotate_token()
            .times(1)
            .returning(move |_, _, _| {
                Ok(RotationOutcome::Rotated {
                    token: rotated_token.clone(),
                    plaintext: "new-plain-token".to_string(),
                })
            });

        let mut container = mock_container();
        container.users = Arc::new(mock_users);
        container.profiles = Arc::new(mock_profiles);
        container.refresh_tokens = Arc::new(mock_refresh_tokens);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(refresh),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/refresh")
            .insert_header((
                actix_web::http::header::COOKIE,
                format!(
                    "refresh_token={}; refresh_token={}",
                    invalid_refresh_token, valid_refresh_token
                ),
            ))
            .to_request();
        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

        let cookies: Vec<_> = resp
            .headers()
            .get_all(actix_web::http::header::SET_COOKIE)
            .filter_map(|value| value.to_str().ok())
            .collect();
        assert!(cookies.iter().any(|cookie| cookie.contains("Path=/")));
        assert!(
            cookies
                .iter()
                .any(|cookie| cookie.contains("Path=/api/v1/auth"))
        );
    }

    #[actix_web::test]
    async fn logout_clears_refresh_cookie_even_when_token_is_missing() {
        let container = mock_container();

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(logout),
        )
        .await;

        let req = test::TestRequest::post().uri("/logout").to_request();
        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

        let set_cookie = resp
            .headers()
            .get(actix_web::http::header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        assert!(set_cookie.contains("refresh_token="));
        assert!(set_cookie.contains("Max-Age=0"));
    }

    #[actix_web::test]
    async fn confirm_rejects_invalid_confirmation_token() {
        let mut mock_users = MockIUserRepository::new();

        mock_users
            .expect_confirm_email()
            .withf(|token_digest| token_digest.contains(':') && token_digest.len() > 64)
            .times(1)
            .returning(|_| Ok(None));

        let mut container = mock_container();
        container.users = Arc::new(mock_users);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(confirm),
        )
        .await;

        let req = test::TestRequest::get()
            .uri("/confirm?token=plain-confirmation-token")
            .to_request();

        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::BAD_REQUEST);
    }

    #[actix_web::test]
    async fn confirm_accepts_valid_confirmation_token_digest() {
        let mut mock_users = MockIUserRepository::new();

        mock_users
            .expect_confirm_email()
            .withf(|token_digest| token_digest.contains(':') && token_digest.len() > 64)
            .times(1)
            .returning(|_| Ok(Some((Uuid::new_v4(), false))));

        let mut container = mock_container();
        container.users = Arc::new(mock_users);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(confirm),
        )
        .await;

        let req = test::TestRequest::get()
            .uri("/confirm?token=plain-confirmation-token")
            .to_request();

        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    }

    #[actix_web::test]
    async fn recover_password_stores_only_reset_token_digest() {
        let mut mock_users = MockIUserRepository::new();

        mock_users
            .expect_find_by_email()
            .withf(|blind_index| blind_index.len() == 32)
            .times(1)
            .returning(|_| Ok(Some(test_user("user@example.com"))));

        mock_users
            .expect_create_password_reset_token()
            .withf(|_, token_digest, _| token_digest.contains(':') && token_digest.len() > 64)
            .times(1)
            .returning(|_, _, _| Ok(1));

        let mut container = mock_container();
        container.users = Arc::new(mock_users);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(recover_password),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/recover")
            .set_json(json!({
                "email": "user@example.com"
            }))
            .to_request();

        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    }

    #[actix_web::test]
    async fn recover_password_ignores_unknown_email() {
        let mut mock_users = MockIUserRepository::new();

        mock_users
            .expect_find_by_email()
            .withf(|blind_index| blind_index.len() == 32)
            .times(1)
            .returning(|_| Ok(None));

        mock_users.expect_create_password_reset_token().times(0);

        let mut container = mock_container();
        container.users = Arc::new(mock_users);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(recover_password),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/recover")
            .set_json(json!({
                "email": "missing@example.com"
            }))
            .to_request();

        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    }

    #[actix_web::test]
    async fn reset_password_rejects_expired_token_digest() {
        let mut mock_users = MockIUserRepository::new();
        let mut user = test_user("user@example.com");
        user.reset_password_sent_at = Some(OffsetDateTime::now_utc() - TimeDuration::hours(3));

        mock_users
            .expect_find_by_reset_token_digest()
            .withf(|token_digest| token_digest.contains(':') && token_digest.len() > 64)
            .times(1)
            .returning(move |_| Ok(Some(user.clone())));

        mock_users.expect_consume_reset_token().times(0);

        let mut container = mock_container();
        container.users = Arc::new(mock_users);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(reset_password),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/reset")
            .set_json(json!({
                "token": "plain-reset-token",
                "password": "S3cur3P@ssw0rd!",
                "password_confirmation": "S3cur3P@ssw0rd!"
            }))
            .to_request();

        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::BAD_REQUEST);
    }

    #[actix_web::test]
    async fn reset_password_accepts_valid_token_digest() {
        let mut mock_users = MockIUserRepository::new();
        let mut user = test_user("user@example.com");
        // Set reset_password_sent_at to a valid time (within 2 hours)
        user.reset_password_sent_at = Some(OffsetDateTime::now_utc() - TimeDuration::minutes(30));
        let expected_user_id = user.id;

        // Clone user for both mock expectations to avoid move issues
        let user_for_token = user.clone();
        let user_for_find = user.clone();

        mock_users
            .expect_find_by_reset_token_digest()
            .withf(|token_digest| token_digest.contains(':') && token_digest.len() > 64)
            .times(1)
            .returning(move |_| Ok(Some(user_for_token.clone())));

        mock_users
            .expect_consume_reset_token()
            .withf(
                move |user_id, _token_digest, hashed_password, _sent_after| {
                    *user_id == expected_user_id
                        && hashed_password != "S3cur3P@ssw0rd!"
                        && verify_password("S3cur3P@ssw0rd!", hashed_password).unwrap_or(false)
                },
            )
            .times(1)
            .returning(|_, _, _, _| Ok(1));

        // Mock find for email decryption
        mock_users
            .expect_find()
            .withf(move |user_id| *user_id == expected_user_id)
            .times(1)
            .returning(move |_| Ok(user_for_find.clone()));

        let mut mock_refresh = MockIRefreshTokenRepository::new();
        mock_refresh
            .expect_revoke_all_for_user()
            .withf(move |user_id| *user_id == expected_user_id)
            .times(1)
            .returning(|_| Ok(0));

        let mut container = mock_container();
        container.users = Arc::new(mock_users);
        container.refresh_tokens = Arc::new(mock_refresh);
        let data = web::Data::new(container);
        let blacklist = data.access_token_blacklist.clone();

        let app = test::init_service(App::new().app_data(data).service(reset_password)).await;

        let req = test::TestRequest::post()
            .uri("/reset")
            .set_json(json!({
                "token": "plain-reset-token",
                "password": "S3cur3P@ssw0rd!",
                "password_confirmation": "S3cur3P@ssw0rd!"
            }))
            .to_request();

        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

        // A password reset is the post-compromise recovery path: it must
        // invalidate every previously issued access token (credential
        // epoch), not just the refresh tokens.
        let epoch = blacklist
            .credential_epoch(&expected_user_id)
            .await
            .expect("credential epoch lookup failed");
        assert!(
            epoch.is_some(),
            "reset_password must set the credential epoch"
        );
    }

    #[actix_web::test]
    async fn refresh_cookie_is_http_only_and_scoped() {
        let cookie = build_refresh_cookie(&mock_app_config(), "plain-refresh-token");

        assert!(cookie.http_only().unwrap_or(false));
        assert_eq!(cookie.path(), Some("/api/v1/auth"));
        assert_eq!(
            clear_legacy_refresh_cookie(&mock_app_config()).path(),
            Some("/"),
            "the legacy broad-path cookie is the one being cleared"
        );
        assert_eq!(cookie.same_site(), Some(SameSite::Lax));
        assert_eq!(cookie.value(), "plain-refresh-token");
    }

    #[actix_web::test]
    async fn clear_refresh_cookie_expires_cookie_value() {
        let cookie = clear_refresh_cookie(&mock_app_config());

        assert_eq!(cookie.value(), "");
        assert_eq!(cookie.max_age().map(|age| age.whole_seconds()), Some(0));
    }
}

#[cfg(test)]
mod login_timing_tests {
    use std::sync::Arc;

    use actix_web::{App, test, web};

    use super::tests::test_user;
    use super::*;
    use crate::repositories::mocks::mock_container;

    async fn login_elapsed(container: AppContainer, email: &str, password: &str) -> u128 {
        let app = actix_web::test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .service(web::scope("/api/v1/auth").configure(config)),
        )
        .await;

        let started = std::time::Instant::now();
        let resp = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/api/v1/auth/login")
                .set_json(serde_json::json!({ "email": email, "password": password }))
                .to_request(),
        )
        .await;
        let elapsed = started.elapsed().as_millis();
        assert_eq!(
            resp.status(),
            actix_web::http::StatusCode::UNAUTHORIZED,
            "both paths must reject with the generic credentials error"
        );
        elapsed
    }

    #[actix_web::test]
    async fn unknown_account_costs_the_same_as_a_wrong_password() {
        // A not-found branch that returns before any Argon2 work makes the
        // response measurably faster, which enumerates registered addresses.
        // A known account with a wrong password: the Argon2 verification runs
        // and `record_failed_login` records the attempt.
        let mut container = mock_container();
        let user = test_user("known@example.com");
        let mut mock_users = crate::repositories::users_repository::MockIUserRepository::new();
        let found_user = user.clone();
        mock_users
            .expect_find_by_email()
            .times(1)
            .returning(move |_| Ok(Some(user.clone())));
        mock_users
            .expect_record_failed_login()
            .times(1)
            .returning(|_, _, _| Ok(1));
        mock_users
            .expect_find()
            .times(1)
            .returning(move |_| Ok(found_user.clone()));
        container.users = Arc::new(mock_users);

        let wrong_password = login_elapsed(container, "known@example.com", "NotThePassword1").await;

        // An unregistered address: the lookup finds nothing and the dummy
        // Argon2 verification is what the timing is measured against. Neither
        // path counts the users table anymore, so the comparison stays honest.
        let mut container = mock_container();
        let mut mock_users = crate::repositories::users_repository::MockIUserRepository::new();
        mock_users
            .expect_find_by_email()
            .times(1)
            .returning(|_| Ok(None));
        container.users = Arc::new(mock_users);

        let unknown_account =
            login_elapsed(container, "nobody@example.com", "NotThePassword1").await;

        assert!(
            unknown_account >= wrong_password / 2,
            "unknown-account login took {unknown_account}ms vs {wrong_password}ms for a wrong password"
        );
    }

    #[actix_web::test]
    async fn extract_refresh_cookies_caps_the_candidate_list() {
        let header = (0..12)
            .map(|index| format!("refresh_token=token-{index}"))
            .collect::<Vec<_>>()
            .join("; ");
        let req = test::TestRequest::get()
            .insert_header(("Cookie", header))
            .to_http_request();

        assert_eq!(extract_refresh_cookies(&req).len(), 8);
    }

    #[actix_web::test]
    async fn logout_revokes_refresh_first_and_fails_closed_on_blacklist_error() {
        use crate::models::refresh_token::RefreshToken;

        let mut container = mock_container();

        let stored = RefreshToken {
            id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            token_hash: "hash".to_string(),
            device_info: None,
            ip_address: None,
            expires_at: OffsetDateTime::now_utc() + time::Duration::days(1),
            revoked_at: None,
            created_at: OffsetDateTime::now_utc(),
            updated_at: OffsetDateTime::now_utc(),
        };
        let mut refresh_repo =
            crate::repositories::refresh_tokens_repository::MockIRefreshTokenRepository::new();
        // The Bearer token is not a verifiable JWT, so no identity is
        // trusted: only the presented refresh cookie is revoked.
        refresh_repo
            .expect_find_valid_by_token()
            .times(1)
            .returning(move |_, _| Ok(Some(stored.clone())));
        refresh_repo.expect_revoke().times(1).returning(|_| Ok(1));
        container.refresh_tokens = Arc::new(refresh_repo);

        // Nothing listens on 6399: blacklisting the access token fails.
        let dead_pool = deadpool_redis::Config::from_url("redis://127.0.0.1:6399")
            .create_pool(Some(deadpool_redis::Runtime::Tokio1))
            .expect("dead redis pool builds");
        container.access_token_blacklist = Arc::new(
            crate::repositories::access_token_blacklist::AccessTokenBlacklist::new(dead_pool),
        );

        let req = test::TestRequest::post()
            .uri("/logout")
            .insert_header((
                actix_web::http::header::AUTHORIZATION,
                "Bearer some-access-token",
            ))
            .insert_header(("Cookie", "refresh_token=plain-refresh-token"))
            .to_http_request();

        let result = logout_handler(req, &container).await;
        assert!(
            result.is_err(),
            "a failed blacklist must surface instead of a fake logout success"
        );
    }
}

/// Build the audit entry describing a successful registration.
///
/// The entry carries the caller address (the real client IP, proxy-aware) and
/// the user agent, so a registration campaign can be reviewed afterwards. The
/// email address itself stays out: only its fingerprint is stored, exactly
/// like in the structured logs.
fn build_registration_audit_entry(
    user_id: Uuid,
    client_ip: Option<std::net::IpAddr>,
    user_agent: Option<String>,
    email_fingerprint: &str,
) -> crate::models::audit_log::NewAuditLog {
    use ipnet::IpNet;

    // Host addresses are stored with their full prefix (/32, /128): an audit
    // entry must name the exact client, not a network.
    let ip_address = client_ip.and_then(|ip| match ip {
        std::net::IpAddr::V4(v4) => format!("{v4}/32").parse::<IpNet>().ok(),
        std::net::IpAddr::V6(v6) => format!("{v6}/128").parse::<IpNet>().ok(),
    });

    crate::models::audit_log::NewAuditLog {
        actor_user_id: Some(user_id),
        actor_role_snapshot: Some("user:self".to_string()),
        action: "auth.register".to_string(),
        resource_type: "user".to_string(),
        resource_id: Some(user_id),
        ip_address,
        user_agent,
        request_id: None,
        changes: serde_json::json!({}),
        metadata: serde_json::json!({ "email_fingerprint": email_fingerprint }),
        prev_hash: None,
        hash: String::new(),
        anchor_hmac: None,
    }
}

#[cfg(test)]
mod registration_audit_tests {
    //! The registration audit entry is the forensic trail of a registration
    //! campaign: it must record who registered, from where, with which client —
    //! and never the plaintext email address.

    use super::*;

    #[test]
    fn registration_audit_entry_records_who_and_where_without_the_plaintext_email() {
        let user_id = Uuid::new_v4();
        let entry = build_registration_audit_entry(
            user_id,
            Some("198.51.100.44".parse().unwrap()),
            Some("curl/8.4.0".to_string()),
            "fingerprint-abc",
        );

        assert_eq!(entry.action, "auth.register");
        assert_eq!(entry.resource_type, "user");
        assert_eq!(entry.resource_id, Some(user_id));
        assert_eq!(entry.user_agent.as_deref(), Some("curl/8.4.0"));
        assert_eq!(
            entry.ip_address.map(|net| net.to_string()),
            Some("198.51.100.44/32".to_string()),
        );
        assert_eq!(entry.metadata["email_fingerprint"], "fingerprint-abc");
        assert!(
            !entry.metadata.to_string().contains('@'),
            "the audit entry must not carry a plaintext email address"
        );
    }

    #[test]
    fn registration_audit_entry_tolerates_a_missing_ip_and_user_agent() {
        let entry = build_registration_audit_entry(Uuid::new_v4(), None, None, "fingerprint-abc");
        assert!(entry.ip_address.is_none());
        assert!(entry.user_agent.is_none());
        assert_eq!(entry.action, "auth.register");
    }

    #[test]
    fn registration_audit_entry_keeps_ipv6_hosts_precise() {
        let entry = build_registration_audit_entry(
            Uuid::new_v4(),
            Some("2001:db8::1".parse().unwrap()),
            None,
            "fingerprint-abc",
        );
        assert_eq!(
            entry.ip_address.map(|net| net.to_string()),
            Some("2001:db8::1/128".to_string()),
        );
    }
}
