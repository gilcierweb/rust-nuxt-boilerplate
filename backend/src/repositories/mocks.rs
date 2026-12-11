use std::sync::Arc;

use crate::config::app_config::AppConfig;
use crate::config::test_config::test_config;
use crate::repositories::api_keys_repository::MockIApiKeyRepository;
use crate::repositories::audit_logs_repository::MockIAuditLogRepository;
use crate::repositories::container::AppContainer;
use crate::repositories::magic_link_token_repository::MockIMagicLinkTokenRepository;
use crate::repositories::permissions_repository::MockIPermissionRepository;
use crate::repositories::profiles_repository::MockIProfileRepository;
use crate::repositories::refresh_tokens_repository::MockIRefreshTokenRepository;
use crate::repositories::roles_repository::MockIRoleRepository;
use crate::repositories::user_roles_repository::MockIUserRoleRepository;
use crate::repositories::users_repository::MockIUserRepository;
use crate::services::cache_service::CacheManager;

/// Build a deterministic test `AppConfig` (shared with other modules).
pub fn mock_app_config() -> AppConfig {
    test_config()
}

/// A confirmed, unlocked user with a protected email, for handler tests.
pub fn mock_user(email: &str) -> crate::models::user::User {
    use time::OffsetDateTime;
    use uuid::Uuid;

    let security = crate::security::SecurityService::from_config(&mock_app_config()).unwrap();
    let protected_email = security.protect_email(email).unwrap();

    let now = OffsetDateTime::now_utc();
    crate::models::user::User {
        id: Uuid::new_v4(),
        email_blind_index: protected_email.blind_index,
        email_encrypted: protected_email.encrypted,
        encrypted_password: crate::services::auth_service::password::hash_password(
            "CorrectPassword1",
            &mock_app_config(),
        )
        .unwrap(),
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

pub fn mock_container() -> AppContainer {
    let redis_cfg = deadpool_redis::Config::from_url("redis://127.0.0.1:6379");
    let pool = redis_cfg
        .create_pool(Some(deadpool_redis::Runtime::Tokio1))
        .unwrap();

    let cache = Arc::new(CacheManager::from_pool(
        pool.clone(),
        std::time::Duration::from_secs(60),
    ));

    let config = test_config();
    let email_service = Arc::new(crate::services::email_service::EmailService::new(&config));

    let users_repo = Arc::new(MockIUserRepository::new());

    // Database-backed API keys resolve to nothing in handler tests unless
    // a test installs its own expectations on the container field.
    let mut api_keys_mock = MockIApiKeyRepository::new();
    api_keys_mock
        .expect_find_valid_by_digest()
        .returning(|_| Ok(None));
    api_keys_mock.expect_touch_last_used().returning(|_| Ok(1));

    AppContainer {
        config: Arc::new(config),
        cache,
        users: users_repo.clone(),
        profiles: Arc::new(MockIProfileRepository::new()),
        refresh_tokens: Arc::new(MockIRefreshTokenRepository::new()),
        user_roles: Arc::new(MockIUserRoleRepository::new()),
        roles: Arc::new(MockIRoleRepository::new()),
        permissions: Arc::new(MockIPermissionRepository::new()),
        domain_audit_logs: Arc::new(MockIAuditLogRepository::new()),
        magic_link_tokens: Arc::new(MockIMagicLinkTokenRepository::new()),
        api_keys: Arc::new(api_keys_mock),
        access_token_blacklist: Arc::new(
            crate::repositories::access_token_blacklist::AccessTokenBlacklist::new(pool),
        ),
        email_service,
    }
}
