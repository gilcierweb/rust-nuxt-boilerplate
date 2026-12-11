#![allow(dead_code)]

use std::sync::Arc;

use crate::config::app_config::AppConfig;
use crate::db::database::DBPool;
use crate::repositories::access_token_blacklist::AccessTokenBlacklist;
use crate::repositories::api_keys_repository::{ApiKeysRepository, IApiKeyRepository};
use crate::repositories::audit_logs_repository::{AuditLogsRepository, IAuditLogRepository};
use crate::repositories::magic_link_token_repository::{
    IMagicLinkTokenRepository, MagicLinkTokenRepository,
};
use crate::repositories::permissions_repository::{IPermissionRepository, PermissionsRepository};
use crate::repositories::profiles_repository::{IProfileRepository, ProfilesRepository};
use crate::repositories::refresh_tokens_repository::{
    IRefreshTokenRepository, RefreshTokensRepository,
};
use crate::repositories::roles_repository::{IRoleRepository, RolesRepository};
use crate::repositories::user_roles_repository::{IUserRoleRepository, UserRolesRepository};
use crate::repositories::users_repository::{IUserRepository, UsersRepository};
use crate::services::email_service::EmailService;

pub struct AppContainer {
    pub config: Arc<AppConfig>,
    pub cache: Arc<crate::services::cache_service::CacheManager>,
    pub users: Arc<dyn IUserRepository>,
    pub profiles: Arc<dyn IProfileRepository>,
    pub refresh_tokens: Arc<dyn IRefreshTokenRepository>,
    pub user_roles: Arc<dyn IUserRoleRepository>,
    pub roles: Arc<dyn IRoleRepository>,
    pub permissions: Arc<dyn IPermissionRepository>,
    pub domain_audit_logs: Arc<dyn IAuditLogRepository>,
    pub magic_link_tokens: Arc<dyn IMagicLinkTokenRepository>,
    pub api_keys: Arc<dyn IApiKeyRepository>,
    pub access_token_blacklist: Arc<AccessTokenBlacklist>,
    /// Shared email service (Rails-style mailer sender). Cheap to clone via
    /// `Arc`; reuses the underlying reqwest client and template engine across
    /// requests instead of rebuilding them per handler invocation.
    pub email_service: Arc<EmailService>,
}

impl AppContainer {
    pub fn new(pool: DBPool, redis_pool: deadpool_redis::Pool, config: AppConfig) -> Self {
        let cache = Arc::new(crate::services::cache_service::CacheManager::from_pool(
            redis_pool.clone(),
            std::time::Duration::from_secs(3600),
        ));
        let email_service = Arc::new(EmailService::new(&config));

        let users_repo = Arc::new(UsersRepository::new(pool.clone()));

        // The first active JWT secret doubles as the audit anchor key
        // (domain-separated by the `audit-anchor-v1:` MAC prefix), the
        // same sharing every instance already needs for tokens.
        let audit_repo = AuditLogsRepository::new(pool.clone());
        let audit_repo = match config.jwt_secrets.first() {
            Some(signing) => audit_repo.with_anchor_secret(signing.secret.clone()),
            None => audit_repo,
        };

        Self {
            config: Arc::new(config),
            cache,
            users: users_repo.clone(),
            profiles: Arc::new(ProfilesRepository::new(pool.clone())),
            refresh_tokens: Arc::new(RefreshTokensRepository::new(pool.clone())),
            user_roles: Arc::new(UserRolesRepository::new(pool.clone())),
            roles: Arc::new(RolesRepository::new(pool.clone())),
            permissions: Arc::new(PermissionsRepository::new(pool.clone())),
            domain_audit_logs: Arc::new(audit_repo),
            magic_link_tokens: Arc::new(MagicLinkTokenRepository::new(pool.clone())),
            api_keys: Arc::new(ApiKeysRepository::new(pool.clone())),
            access_token_blacklist: Arc::new(AccessTokenBlacklist::new(redis_pool)),
            email_service,
        }
    }
}
