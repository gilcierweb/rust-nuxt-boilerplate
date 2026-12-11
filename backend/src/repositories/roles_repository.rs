use std::collections::HashSet;
use std::sync::Arc;

use diesel::AggregateExpressionMethods;
use diesel::BoolExpressionMethods;
use diesel::JoinOnDsl;
use diesel::expression_methods::NullableExpressionMethods;
use diesel::{ExpressionMethods, OptionalExtension, QueryDsl, SelectableHelper};
use diesel_async::AsyncPgConnection;
use diesel_async::RunQueryDsl;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::DBPool;
use crate::DbPoolExt;
use crate::authz::ability::PermissionEffect;
use crate::db::functions::matches_fragment;
use crate::db::schema::roles as roles_table;
use crate::models::permission::{NewRolePermissionLink, RolePermissionItem};
use crate::models::role::{NewRole, Role};
pub use crate::repositories::traits::roles_trait::{IRoleRepository, RoleMemberItem};
use crate::security::SecurityService;
use crate::utils::pagination::{ListParams, PaginatedResponse, PaginationParams};

/// Outcome of the guarded transactional role deletion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleDestroyOutcome {
    Deleted { affected_user_ids: Vec<Uuid> },
    AdministratorRole,
    DefaultRole,
    LastAdministratorSource,
    NotFound,
}

/// Outcome of a role creation guarded by the name-free check.
#[derive(Debug, Clone)]
pub enum RoleCreateOutcome {
    Created(Role),
    NameTaken,
}

/// Outcome of a guarded role update: every policy refusal of the handler
/// reads as a variant, so the check and the write stay one transaction.
#[derive(Debug, Clone)]
pub enum RoleUpdateOutcome {
    Updated(Role),
    NotFound,
    ProtectedName,
    NameTaken,
    LastAdministratorSource,
    Escalation,
}

/// Outcome of a guarded permission-link replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleLinksReplaceOutcome {
    Replaced(usize),
    NotFound,
    LastAdministratorSource,
    Escalation,
    UnknownCode,
}

/// Serialize every administrator-guarded role mutation across instances.
/// One raw statement: Diesel has no typed advisory lock.
async fn lock_administrator_guard(conn: &mut AsyncPgConnection) -> diesel::QueryResult<usize> {
    diesel::sql_query("SELECT pg_advisory_xact_lock(hashtext('administrator_guard'))")
        .execute(conn)
        .await
}

/// The class level roles holding every one of `codes`, read on the given
/// connection so guarded transactions compute it under their lock.
async fn roles_holding_all_codes(
    conn: &mut AsyncPgConnection,
    codes: &[String],
) -> diesel::QueryResult<Vec<Uuid>> {
    use crate::db::schema::{permissions, roles, roles_permissions};

    roles_permissions::table
        .inner_join(permissions::table)
        .inner_join(roles::table)
        .filter(
            roles_permissions::effect
                .eq(0)
                .and(permissions::code.eq_any(codes))
                .and(roles::resource_type.is_null())
                .and(roles::resource_id.is_null()),
        )
        .group_by(roles_permissions::role_id)
        .select(roles_permissions::role_id)
        .having(
            diesel::dsl::count(permissions::code)
                .aggregate_distinct()
                .eq(codes.len() as i64),
        )
        .load(conn)
        .await
}

pub struct RolesRepository {
    db: DBPool,
}

impl RolesRepository {
    pub fn new(pool: DBPool) -> Self {
        Self { db: pool }
    }
}

#[cfg(test)]
pub use crate::repositories::traits::roles_trait::MockIRoleRepository;

/// The display name of a member: the full name, else first and last joined.
fn display_name(
    first_name: Option<&str>,
    last_name: Option<&str>,
    full_name: Option<&str>,
) -> Option<String> {
    full_name.map(str::to_string).or_else(|| {
        let parts: Vec<&str> = [first_name, last_name]
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty())
            .collect();
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" "))
        }
    })
}

#[async_trait::async_trait]
impl IRoleRepository for RolesRepository {
    async fn all(&self) -> diesel::QueryResult<Vec<Role>> {
        self.db
            .run(|conn| Box::pin(async move { roles_table::table.load::<Role>(conn).await }))
            .await
    }

    async fn find(&self, id: &Uuid) -> diesel::QueryResult<Role> {
        let id = *id;
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    roles_table::table
                        .find(id)
                        .select(Role::as_select())
                        .first::<Role>(conn)
                        .await
                })
            })
            .await
    }

    async fn find_by_name(&self, name: &str) -> diesel::QueryResult<Option<Role>> {
        let name = name.to_string();
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    roles_table::table
                        .filter(roles_table::dsl::name.eq(name))
                        .select(Role::as_select())
                        .first::<Role>(conn)
                        .await
                        .optional()
                })
            })
            .await
    }

    async fn find_administrator_role(&self) -> diesel::QueryResult<Option<Role>> {
        use crate::authz::guards::ADMINISTRATOR_ROLE_NAME;

        self.db
            .run(move |conn| {
                Box::pin(async move {
                    roles_table::table
                        .filter(roles_table::dsl::name.eq(ADMINISTRATOR_ROLE_NAME))
                        .filter(roles_table::dsl::resource_id.is_null())
                        .order_by(roles_table::dsl::created_at.asc())
                        .select(Role::as_select())
                        .first::<Role>(conn)
                        .await
                        .optional()
                })
            })
            .await
    }

    async fn create(&self, item: &NewRole) -> diesel::QueryResult<Role> {
        let item = item.clone();
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    diesel::insert_into(roles_table::table)
                        .values(&item)
                        .returning(Role::as_returning())
                        .get_result(conn)
                        .await
                })
            })
            .await
    }

    async fn create_if_name_free(&self, item: &NewRole) -> diesel::QueryResult<RoleCreateOutcome> {
        let item = item.clone();
        self.db
            .run_transaction(move |conn| {
                Box::pin(async move {
                    lock_administrator_guard(conn).await?;

                    let holder: Option<Uuid> = roles_table::table
                        .select(roles_table::id)
                        .filter(roles_table::name.eq(&item.name))
                        .first(conn)
                        .await
                        .optional()?;
                    if holder.is_some() {
                        return Ok(RoleCreateOutcome::NameTaken);
                    }

                    let created = diesel::insert_into(roles_table::table)
                        .values(&item)
                        .returning(Role::as_returning())
                        .get_result(conn)
                        .await?;
                    Ok(RoleCreateOutcome::Created(created))
                })
            })
            .await
    }

    async fn update_guarded(
        &self,
        id: &Uuid,
        item: &NewRole,
        administrator_codes: &[String],
        actor_allow: &HashSet<String>,
    ) -> diesel::QueryResult<RoleUpdateOutcome> {
        let role_id = *id;
        let item = item.clone();
        let codes = administrator_codes.to_vec();
        let actor_allow = actor_allow.clone();
        self.db
            .run_transaction(move |conn| {
                Box::pin(async move {
                    use crate::db::schema::{permissions, roles_permissions};

                    lock_administrator_guard(conn).await?;

                    let current: Option<Role> = roles_table::table
                        .select(Role::as_select())
                        .for_update()
                        .find(role_id)
                        .first(conn)
                        .await
                        .optional()?;
                    let Some(current) = current else {
                        return Ok(RoleUpdateOutcome::NotFound);
                    };

                    // The protected names the system depends on cannot be
                    // renamed away, checked on the locked row.
                    if current.name != item.name
                        && crate::authz::guards::PROTECTED_ROLE_NAMES
                            .contains(&current.name.as_str())
                    {
                        return Ok(RoleUpdateOutcome::ProtectedName);
                    }

                    let name_holder: Option<Uuid> = roles_table::table
                        .select(roles_table::id)
                        .filter(roles_table::name.eq(&item.name))
                        .first(conn)
                        .await
                        .optional()?;
                    if let Some(holder) = name_holder
                        && holder != role_id
                    {
                        return Ok(RoleUpdateOutcome::NameTaken);
                    }

                    let was_class_level =
                        current.resource_type.is_none() && current.resource_id.is_none();
                    let becomes_class_level =
                        item.resource_type.is_none() && item.resource_id.is_none();

                    // Scoping a role that is an administrator source today
                    // would empty the class level sources at once.
                    if was_class_level && !becomes_class_level {
                        let holders = roles_holding_all_codes(conn, &codes).await?;
                        if holders.iter().all(|holder| *holder == role_id) {
                            return Ok(RoleUpdateOutcome::LastAdministratorSource);
                        }
                    }

                    // Unscoping promotes the links to class level: the actor
                    // must already hold every allow code the role carries.
                    if !was_class_level && becomes_class_level {
                        let link_codes: Vec<String> = roles_permissions::table
                            .inner_join(permissions::table)
                            .filter(
                                roles_permissions::role_id
                                    .eq(role_id)
                                    .and(roles_permissions::effect.eq(0)),
                            )
                            .select(permissions::code)
                            .load(conn)
                            .await?;
                        let role_allow = crate::authz::ability::expand_allow_codes(&link_codes);
                        if !role_allow.is_subset(&actor_allow) {
                            return Ok(RoleUpdateOutcome::Escalation);
                        }
                    }

                    let updated = diesel::update(roles_table::table.find(role_id))
                        .set((
                            roles_table::name.eq(item.name),
                            roles_table::resource_type.eq(item.resource_type),
                            roles_table::resource_id.eq(item.resource_id),
                            roles_table::updated_at.eq(OffsetDateTime::now_utc()),
                        ))
                        .returning(Role::as_returning())
                        .get_result(conn)
                        .await?;
                    Ok(RoleUpdateOutcome::Updated(updated))
                })
            })
            .await
    }

    async fn update(&self, id: &Uuid, item: &NewRole) -> diesel::QueryResult<Role> {
        let item = item.clone();
        let role_id = *id;
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    use crate::db::schema::roles::dsl::*;
                    diesel::update(roles_table::table.find(role_id))
                        .set((
                            name.eq(item.name),
                            resource_type.eq(item.resource_type),
                            resource_id.eq(item.resource_id),
                            updated_at.eq(OffsetDateTime::now_utc()),
                        ))
                        .returning(Role::as_returning())
                        .get_result(conn)
                        .await
                })
            })
            .await
    }

    async fn destroy(&self, id: &Uuid) -> diesel::QueryResult<usize> {
        let id = *id;
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    diesel::delete(roles_table::table.find(id))
                        .execute(conn)
                        .await
                })
            })
            .await
    }

    async fn destroy_with_affected_users(
        &self,
        id: &Uuid,
        administrator_codes: &[String],
        administrator_role_name: &str,
        default_role_name: &str,
    ) -> diesel::QueryResult<RoleDestroyOutcome> {
        let role_id = *id;
        let codes = administrator_codes.to_vec();
        let administrator_role_name = administrator_role_name.to_string();
        let default_role_name = default_role_name.to_string();
        self.db
            .run_transaction(move |conn| {
                Box::pin(async move {
                    use crate::db::schema::users_roles;

                    // Serialize guarded deletions across instances: a
                    // per-process mutex cannot see other app servers, this
                    // transaction lock can.
                    lock_administrator_guard(conn).await?;

                    let existing: Option<(Uuid, String)> = roles_table::table
                        .select((roles_table::id, roles_table::name))
                        .for_update()
                        .find(role_id)
                        .first(conn)
                        .await
                        .optional()?;
                    let Some((_, current_name)) = existing else {
                        return Ok(RoleDestroyOutcome::NotFound);
                    };

                    // The administrator role is the one every deployment
                    // keeps, and the registration resolves its default role
                    // by name: neither row may disappear.
                    if current_name == administrator_role_name {
                        return Ok(RoleDestroyOutcome::AdministratorRole);
                    }
                    if current_name == default_role_name {
                        return Ok(RoleDestroyOutcome::DefaultRole);
                    }

                    // Holders-after, computed under the lock: roles that
                    // keep every administrator code once this one is gone.
                    let holders = roles_holding_all_codes(conn, &codes).await?;
                    if holders.iter().all(|holder| *holder == role_id) {
                        return Ok(RoleDestroyOutcome::LastAdministratorSource);
                    }

                    // Snapshot the affected users under the role row lock:
                    // a concurrent assignment referencing this role waits
                    // on the FK share lock and fails against the deleted
                    // row instead of being cascaded past the revocation.
                    let affected_user_ids: Vec<Uuid> = users_roles::table
                        .select(users_roles::user_id)
                        .filter(users_roles::role_id.eq(role_id))
                        .load(conn)
                        .await?;

                    diesel::delete(roles_table::table.find(role_id))
                        .execute(conn)
                        .await?;

                    Ok(RoleDestroyOutcome::Deleted { affected_user_ids })
                })
            })
            .await
    }

    async fn list_paginated(
        &self,
        params: &PaginationParams,
        search: Option<String>,
    ) -> diesel::QueryResult<PaginatedResponse<Role>> {
        let list_params = ListParams::from(params.clone());
        let search = search
            .map(|value| value.trim().to_lowercase())
            .filter(|value| !value.is_empty());

        self.db
            .run(move |conn| {
                let search = search.clone();
                Box::pin(async move {
                    // The catalog is small: load the rows, filter and sort in
                    // memory, then paginate. The handler already refused a sort
                    // field outside its allowlist, so the branch below only
                    // decides the comparison.
                    let mut query = roles_table::table.into_boxed();
                    if let Some(term) = search {
                        let pattern = format!("%{term}%");
                        query =
                            query.filter(matches_fragment(roles_table::name.nullable(), &pattern));
                    }
                    let mut data = query.select(Role::as_select()).load::<Role>(conn).await?;

                    if let Some(sort_by) = list_params.sort_by.as_deref() {
                        let desc = list_params.sort_dir.as_deref() == Some("desc");
                        data.sort_by(|a, b| {
                            let ord = match sort_by {
                                "name" => a.name.cmp(&b.name),
                                "resource_type" => a.resource_type.cmp(&b.resource_type),
                                "created_at" => a.created_at.cmp(&b.created_at),
                                "updated_at" => a.updated_at.cmp(&b.updated_at),
                                "id" => a.id.cmp(&b.id),
                                _ => a.name.cmp(&b.name),
                            };
                            if desc { ord.reverse() } else { ord }
                        });
                    } else {
                        data.sort_by_key(|a| a.name.clone());
                    }

                    // Apply pagination
                    let total_count = data.len() as i64;
                    let offset = list_params.offset() as usize;
                    let limit = list_params.limit() as usize;
                    let data: Vec<_> = data.into_iter().skip(offset).take(limit).collect();

                    Ok(PaginatedResponse::new(
                        data,
                        total_count,
                        list_params.page,
                        list_params.per_page,
                    ))
                })
            })
            .await
    }

    async fn list_permission_links(
        &self,
        role_id: &Uuid,
    ) -> diesel::QueryResult<Vec<RolePermissionItem>> {
        use crate::db::schema::{permissions, roles_permissions};

        let role_id = *role_id;
        self.db
            .run(move |conn| {
                Box::pin(async move {
                    let rows: Vec<(String, i16)> = roles_permissions::table
                        .inner_join(permissions::table)
                        .filter(roles_permissions::role_id.eq(role_id))
                        .select((permissions::code, roles_permissions::effect))
                        .order_by(permissions::code.asc())
                        .load(conn)
                        .await?;

                    Ok(rows
                        .into_iter()
                        .map(|(code, effect)| RolePermissionItem { code, effect })
                        .collect())
                })
            })
            .await
    }

    async fn list_members(
        &self,
        role_id: &Uuid,
        security: Arc<SecurityService>,
    ) -> diesel::QueryResult<Vec<RoleMemberItem>> {
        use crate::db::schema::{profiles, users, users_roles};

        let role_id = *role_id;
        self.db
            .run(move |conn| {
                let security = security.clone();
                Box::pin(async move {
                    let rows: Vec<(
                        Uuid,
                        Vec<u8>,
                        i32,
                        Option<String>,
                        Option<String>,
                        Option<String>,
                    )> = users_roles::table
                        .inner_join(users::table)
                        // A profile is optional, so the join names its own ON
                        // clause: the link table carries no relation to it.
                        .left_join(profiles::table.on(profiles::user_id.eq(users::id)))
                        .filter(users_roles::role_id.eq(role_id))
                        .select((
                            users::id,
                            users::email_encrypted,
                            users::encryption_key_version,
                            // A left joined column is nullable, so the
                            // select clause has to say so.
                            profiles::first_name.nullable(),
                            profiles::last_name.nullable(),
                            profiles::full_name.nullable(),
                        ))
                        .order_by(users::created_at.asc())
                        .load(conn)
                        .await?;

                    let mut members = Vec::with_capacity(rows.len());
                    for (id, email_encrypted, key_version, first_name, last_name, full_name) in rows
                    {
                        let email = security
                            .decrypt_email_fields(&email_encrypted, key_version)
                            .map_err(|error| {
                                diesel::result::Error::DatabaseError(
                                    diesel::result::DatabaseErrorKind::Unknown,
                                    Box::new(error.to_string()),
                                )
                            })?;

                        members.push(RoleMemberItem {
                            id,
                            email,
                            display_name: display_name(
                                first_name.as_deref(),
                                last_name.as_deref(),
                                full_name.as_deref(),
                            ),
                        });
                    }

                    Ok(members)
                })
            })
            .await
    }

    async fn role_ids_holding_all_codes(&self, codes: &[String]) -> diesel::QueryResult<Vec<Uuid>> {
        let codes = codes.to_vec();
        self.db
            .run(move |conn| Box::pin(async move { roles_holding_all_codes(conn, &codes).await }))
            .await
    }

    async fn replace_permission_links_guarded(
        &self,
        role_id: &Uuid,
        items: &[RolePermissionItem],
        administrator_codes: &[String],
        actor_allow: &HashSet<String>,
    ) -> diesel::QueryResult<RoleLinksReplaceOutcome> {
        use crate::db::schema::{permissions, roles_permissions};

        let role_id = *role_id;
        let items = items.to_vec();
        // An unmapped effect never reaches the database: the handler refuses it
        // before calling here, and the fail closed model keeps it impossible.
        if items.iter().any(|item| item.effect().is_none()) {
            return Err(diesel::result::Error::QueryBuilderError(
                "unknown permission effect".into(),
            ));
        }
        let codes = administrator_codes.to_vec();
        let actor_allow = actor_allow.clone();

        self.db
            .run_transaction(move |conn| {
                let items = items.clone();
                Box::pin(async move {
                    lock_administrator_guard(conn).await?;

                    let existing: Option<Uuid> = roles_table::table
                        .select(roles_table::id)
                        .for_update()
                        .find(role_id)
                        .first(conn)
                        .await
                        .optional()?;
                    if existing.is_none() {
                        return Ok(RoleLinksReplaceOutcome::NotFound);
                    }

                    // The roles still holding both administrator codes after
                    // the replacement: every current holder except the
                    // edited one, plus the edited one when the new set
                    // keeps both codes.
                    let holders = roles_holding_all_codes(conn, &codes).await?;
                    let keeps_administrator_codes = codes.iter().all(|code| {
                        items.iter().any(|item| {
                            item.code.trim() == code && item.effect() == Some(PermissionEffect::Can)
                        })
                    });
                    let has_survivor = keeps_administrator_codes
                        || holders.iter().any(|holder| *holder != role_id);
                    if !has_survivor {
                        return Ok(RoleLinksReplaceOutcome::LastAdministratorSource);
                    }

                    // The actor may only grant what they hold.
                    let role_allow: HashSet<String> = items
                        .iter()
                        .filter(|item| item.effect() == Some(PermissionEffect::Can))
                        .map(|item| item.code.trim().to_string())
                        .collect();
                    if !role_allow.is_subset(&actor_allow) {
                        return Ok(RoleLinksReplaceOutcome::Escalation);
                    }

                    if items.is_empty() {
                        diesel::delete(roles_permissions::table)
                            .filter(roles_permissions::role_id.eq(role_id))
                            .execute(conn)
                            .await?;
                        return Ok(RoleLinksReplaceOutcome::Replaced(0));
                    }

                    // One query resolves the id of every code; a code that
                    // does not resolve refuses the whole replacement before
                    // any link is deleted.
                    let wanted: HashSet<String> = items
                        .iter()
                        .map(|item| item.code.trim().to_string())
                        .collect();
                    let wanted_codes: Vec<String> = wanted.iter().cloned().collect();
                    let resolved: Vec<(Uuid, String)> = permissions::table
                        .filter(permissions::code.eq_any(&wanted_codes))
                        .select((permissions::id, permissions::code))
                        .load(conn)
                        .await?;
                    let resolved_codes: HashSet<&str> =
                        resolved.iter().map(|(_, code)| code.as_str()).collect();
                    if !wanted
                        .iter()
                        .all(|code| resolved_codes.contains(code.as_str()))
                    {
                        return Ok(RoleLinksReplaceOutcome::UnknownCode);
                    }

                    diesel::delete(roles_permissions::table)
                        .filter(roles_permissions::role_id.eq(role_id))
                        .execute(conn)
                        .await?;

                    let links: Vec<NewRolePermissionLink> = resolved
                        .iter()
                        .filter_map(|(permission_id, code)| {
                            items
                                .iter()
                                .find(|item| item.code.trim() == code)
                                .map(|item| NewRolePermissionLink {
                                    role_id,
                                    permission_id: *permission_id,
                                    effect: item.effect,
                                })
                        })
                        .collect();

                    diesel::insert_into(roles_permissions::table)
                        .values(&links)
                        .execute(conn)
                        .await?;

                    Ok(RoleLinksReplaceOutcome::Replaced(links.len()))
                })
            })
            .await
    }
}
