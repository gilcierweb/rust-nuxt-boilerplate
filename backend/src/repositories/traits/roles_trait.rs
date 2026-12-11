#![allow(dead_code)]

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use diesel::QueryResult;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::models::permission::RolePermissionItem;
use crate::models::role::{NewRole, Role};
use crate::repositories::roles_repository::{
    RoleCreateOutcome, RoleDestroyOutcome, RoleLinksReplaceOutcome, RoleUpdateOutcome,
};
use crate::security::SecurityService;
use crate::utils::pagination::{PaginatedResponse, PaginationParams};

/// A member of a role: the user, their decrypted email and the display name
/// the admin interface shows.
#[derive(Debug, Serialize, Deserialize, Clone, ToSchema)]
pub struct RoleMemberItem {
    pub id: Uuid,
    pub email: String,
    pub display_name: Option<String>,
}

/// The sort fields the role list accepts. Anything outside the list is a client
/// mistake and the handler answers 422 instead of silently falling back.
pub const ROLE_SORT_FIELDS: [&str; 4] = ["name", "resource_type", "created_at", "updated_at"];

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait IRoleRepository: Send + Sync {
    async fn all(&self) -> QueryResult<Vec<Role>>;
    async fn find(&self, id: &Uuid) -> QueryResult<Role>;
    async fn find_by_name(&self, name: &str) -> QueryResult<Option<Role>>;

    /// The class level role the ability builder reads as the administrator: the
    /// canonical name with no scope, ordered deterministically. The unique index
    /// is (name, scope), so a scoped row of the same name is legal and the
    /// lockout guards must not answer with whichever row comes first.
    async fn find_administrator_role(&self) -> QueryResult<Option<Role>>;
    async fn create(&self, item: &NewRole) -> QueryResult<Role>;
    /// Insert a role only when its name is still free, inside the
    /// administrator guard transaction: a concurrent create of the same
    /// name on another instance cannot slip past the check.
    async fn create_if_name_free(&self, item: &NewRole) -> QueryResult<RoleCreateOutcome>;
    async fn update(&self, id: &Uuid, item: &NewRole) -> QueryResult<Role>;
    /// Update a role in one transaction guarded by the name rules, the
    /// administrator survival check and the unscoping escalation check,
    /// all computed under the administrator guard lock.
    async fn update_guarded(
        &self,
        id: &Uuid,
        item: &NewRole,
        administrator_codes: &[String],
        actor_allow: &HashSet<String>,
    ) -> QueryResult<RoleUpdateOutcome>;
    async fn destroy(&self, id: &Uuid) -> QueryResult<usize>;
    /// Delete a role in one transaction guarded by the protected-name
    /// refusals and the administrator survival check: the role row is
    /// locked, the holders-after set is computed inside the transaction,
    /// and the affected users are read under the same lock, so concurrent
    /// assignments cannot slip past either the guard or the revocation
    /// list across instances.
    async fn destroy_with_affected_users(
        &self,
        id: &Uuid,
        administrator_codes: &[String],
        administrator_role_name: &str,
        default_role_name: &str,
    ) -> QueryResult<RoleDestroyOutcome>;
    async fn list_paginated(
        &self,
        params: &PaginationParams,
        search: Option<String>,
    ) -> QueryResult<PaginatedResponse<Role>>;

    /// The links of a role, as the admin interface reads them back.
    async fn list_permission_links(&self, role_id: &Uuid) -> QueryResult<Vec<RolePermissionItem>>;

    /// The users holding the role, with the decrypted email.
    async fn list_members(
        &self,
        role_id: &Uuid,
        security: Arc<SecurityService>,
    ) -> QueryResult<Vec<RoleMemberItem>>;

    /// The roles holding every one of the codes (the administrator sources).
    /// Scoped never enter: a scoped role grants no class level authority.
    async fn role_ids_holding_all_codes(&self, codes: &[String]) -> QueryResult<Vec<Uuid>>;

    /// Replaces every link of a role in one guarded transaction: the
    /// administrator survival check, the escalation check and the catalog
    /// resolution run under the administrator guard lock, and the old
    /// links are deleted only after every refusal passed, so a refused
    /// replacement keeps the role's previous set.
    async fn replace_permission_links_guarded(
        &self,
        role_id: &Uuid,
        items: &[RolePermissionItem],
        administrator_codes: &[String],
        actor_allow: &HashSet<String>,
    ) -> QueryResult<RoleLinksReplaceOutcome>;
}
