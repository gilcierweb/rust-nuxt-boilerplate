#![allow(dead_code)]

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use diesel::QueryResult;
use diesel::QueryableByName;
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::models::profile::NewProfile;
use crate::models::role::Role;
use crate::models::user::{NewUser, User};
use crate::security::SecurityService;
use crate::utils::pagination::{PaginatedResponse, PaginationParams};

/// Raw grant row produced by `get_user_grants`: one entry per role permission
/// link of the user, with the role scope carried along. `permission_code` and
/// `effect` are nullable because roles without links still surface as rows.
#[derive(Debug, Clone, QueryableByName)]
pub struct RoleGrantRow {
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub role_name: String,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    pub resource_type: Option<String>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    pub resource_id: Option<Uuid>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    pub permission_code: Option<String>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::SmallInt>)]
    pub effect: Option<i16>,
}

/// The sort fields the user list accepts. The email is encrypted, so the order
/// by blind index is not the alphabetical order of the address: the caller
/// sorts by the display name or by the creation date. Anything outside the list
/// is a client mistake and the handler answers 422.
pub const USER_SORT_FIELDS: [&str; 2] = ["display_name", "created_at"];

/// Outcome of a guarded role assignment replacement: every policy refusal
/// of the handler reads as a variant, so the recheck under the
/// administrator guard lock and the write stay one transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserRolesSetOutcome {
    Replaced(usize),
    UserNotFound,
    UnknownRole,
    Escalation,
    LastAdministratorHolder,
    LastAdminRoleAssignment,
}

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait IUserRepository: Send + Sync {
    async fn all(&self) -> QueryResult<Vec<User>>;
    async fn find(&self, id: &Uuid) -> QueryResult<User>;
    async fn create(&self, item: &NewUser) -> QueryResult<User>;
    async fn update(&self, id: &Uuid, item: &NewUser) -> QueryResult<User>;
    async fn destroy(&self, id: &Uuid) -> QueryResult<usize>;
    async fn count(&self) -> QueryResult<i64>;

    async fn find_by_username_or_email(
        &self,
        username_or_email: &str,
        email_blind_index: &[u8],
    ) -> QueryResult<Option<User>>;
    async fn find_by_email(&self, email_blind_index: &[u8]) -> QueryResult<Option<User>>;
    async fn find_by_reset_token_digest(&self, token_digest: &str) -> QueryResult<Option<User>>;
    async fn update_login_info(
        &self,
        id: &Uuid,
        current_sign_in_at: Option<OffsetDateTime>,
        last_sign_in_at: Option<OffsetDateTime>,
        current_sign_in_ip: Option<IpNet>,
        last_sign_in_ip: Option<IpNet>,
    ) -> QueryResult<User>;
    async fn update_password(&self, id: &Uuid, encrypted_password: &str) -> QueryResult<usize>;
    /// Atomically consume a password-reset token: set the new password and
    /// clear the digest only where the digest still matches and the token
    /// was sent after `sent_after`. One row affected means this caller won
    /// the token; zero means it was already consumed or has expired.
    async fn consume_reset_token(
        &self,
        id: &Uuid,
        token_digest: &str,
        encrypted_password: &str,
        sent_after: time::OffsetDateTime,
    ) -> QueryResult<usize>;
    async fn update_reset_token(
        &self,
        id: &Uuid,
        token_digest: Option<String>,
        sent_at: Option<OffsetDateTime>,
    ) -> QueryResult<usize>;
    async fn update_pending_email(
        &self,
        user_id: &Uuid,
        blind_index: &[u8],
        encrypted_email: &[u8],
        token_digest: &str,
        sent_at: OffsetDateTime,
    ) -> QueryResult<usize>;

    /// Replace the registration confirmation token (resend flow).
    async fn set_confirmation_token(
        &self,
        user_id: &Uuid,
        token_digest: &str,
        sent_at: OffsetDateTime,
    ) -> QueryResult<usize>;
    async fn confirm_email(&self, token_digest: &str) -> QueryResult<Option<(Uuid, bool)>>;
    async fn record_failed_login(
        &self,
        user_id: &Uuid,
        max_attempts: i32,
        refresh_token_hash_salt: &str,
    ) -> QueryResult<usize>;
    async fn record_successful_login(
        &self,
        user_id: &Uuid,
        ip: Option<IpNet>,
    ) -> QueryResult<usize>;
    async fn get_user_roles(&self, user_id: &Uuid) -> QueryResult<Vec<String>>;
    async fn get_user_permissions(&self, user_id: &Uuid) -> QueryResult<Vec<String>>;
    /// The roles of the given name that can be assigned to a new account.
    ///
    /// A role bound to a specific subject (`resource_id` set) is never
    /// assignable: it belongs to another account.
    async fn find_assignable_roles_by_name(&self, name: &str) -> QueryResult<Vec<Role>>;
    /// The grants of an active account: a locked (within the lockout
    /// window) or unconfirmed subject reads back no grants at all, so the
    /// ability built from them denies every protected operation.
    async fn get_user_grants(
        &self,
        user_id: &Uuid,
        lockout_duration_secs: i64,
    ) -> QueryResult<Vec<crate::repositories::traits::users_trait::RoleGrantRow>>;
    async fn user_ids_holding_all_codes(&self, codes: &[String]) -> QueryResult<Vec<Uuid>>;

    /// The roles assigned to a user, as the admin interface reads them back.
    async fn find_user_role_assignments(&self, user_id: &Uuid) -> QueryResult<Vec<(Uuid, String)>>;

    /// Replaces every role assignment of a user in one guarded
    /// transaction: existence, escalation and both administrator lockout
    /// guards are rechecked under the administrator guard lock, and the
    /// old links are deleted only after every check passed, so a refused
    /// replacement leaves the user with the previous roles.
    async fn set_user_roles_guarded(
        &self,
        user_id: &Uuid,
        role_ids: &[Uuid],
        administrator_codes: &[String],
        actor_allow: &HashSet<String>,
    ) -> QueryResult<UserRolesSetOutcome>;

    /// The effective allow codes of a role, expanded over the wildcards
    /// (`Manage` and `All` expand to the catalog).
    async fn role_allow_codes(&self, role_id: &Uuid) -> QueryResult<HashSet<String>>;
    async fn create_password_reset_token(
        &self,
        user_id: &Uuid,
        token_digest: &str,
        sent_at: OffsetDateTime,
    ) -> QueryResult<usize>;
    async fn reset_password(&self, token_digest: &str, new_password: &str) -> QueryResult<usize>;
    async fn set_otp_secret(
        &self,
        user_id: &Uuid,
        secret: &str,
        key_version: i32,
    ) -> QueryResult<usize>;
    async fn enable_2fa(
        &self,
        user_id: &Uuid,
        backup_codes: &[Option<String>],
    ) -> QueryResult<usize>;
    async fn disable_2fa(&self, user_id: &Uuid) -> QueryResult<usize>;
    async fn update_backup_codes(
        &self,
        user_id: &Uuid,
        backup_codes: &[Option<String>],
    ) -> QueryResult<usize>;
    /// Atomically consume one backup code: replace the stored list only
    /// where it still equals the snapshot the caller verified against.
    /// One row affected means this caller won the code; zero means a
    /// concurrent consume already took it.
    async fn consume_backup_code(
        &self,
        user_id: &Uuid,
        expected_codes: &[Option<String>],
        updated_codes: &[Option<String>],
    ) -> QueryResult<usize>;
    /// The sort fields the user list accepts. The email is encrypted, so the order
    /// by blind index is not the alphabetical order of the address: the caller
    /// sorts by the display name or by the creation date. Anything outside the list
    /// is a client mistake and the handler answers 422.
    async fn list_paginated(
        &self,
        params: &PaginationParams,
        search: Option<String>,
        security: Arc<SecurityService>,
    ) -> QueryResult<PaginatedResponse<AdminUserLookupItem>>;

    async fn find_by_id_with_profile(
        &self,
        id: &Uuid,
        security: Arc<SecurityService>,
    ) -> QueryResult<AdminUserItem>;

    /// Creates an account in one transaction: the user, its profile and its
    /// first role link. A refused step (a duplicated address, a missing role)
    /// leaves no partial account behind.
    async fn create_account(
        &self,
        user: &NewUser,
        profile: &NewProfile,
        role_id: Uuid,
    ) -> QueryResult<User>;

    /// Stores a freshly computed password hash and records the successful
    /// login that justified it, atomically: the lockout state is cleared and
    /// the sign-in counters advance exactly as in `record_successful_login`.
    async fn rehash_password_and_record_login(
        &self,
        user_id: &Uuid,
        new_encrypted_password: &str,
        ip: Option<IpNet>,
    ) -> QueryResult<()>;
}

/// DTO for paginated user list (includes profile data)
#[derive(Debug, Serialize, Deserialize, Clone, ToSchema)]
pub struct AdminUserLookupItem {
    pub id: Uuid,
    pub email: String,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub full_name: Option<String>,
    pub nickname: Option<String>,
    /// The names of the roles assigned to the user, joined in the same query.
    pub roles: Vec<String>,
}

/// DTO for single user detail (includes profile data)
#[derive(Debug, Serialize, Deserialize, Clone, ToSchema)]
pub struct AdminUserItem {
    pub id: Uuid,
    pub email: String,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub full_name: Option<String>,
    pub nickname: Option<String>,
    pub display_name: Option<String>,
}
