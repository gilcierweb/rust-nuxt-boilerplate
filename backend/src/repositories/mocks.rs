use std::sync::Arc;

use crate::config::app_config::AppConfig;
use crate::config::test_config::test_config;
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
        access_token_blacklist: Arc::new(
            crate::repositories::access_token_blacklist::AccessTokenBlacklist::new(pool),
        ),
        email_service,
    }
}
