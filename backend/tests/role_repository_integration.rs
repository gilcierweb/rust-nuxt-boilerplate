//! Integration tests for the transactional role deletion against a real
//! Postgres: the administrator-survival guard, the affected-user snapshot
//! and the delete itself are one transaction, so a concurrent assignment
//! cannot slip a user past the revocation list.
//!
//! Prerequisites:
//! - Postgres at DATABASE_URL_TEST (default:
//!   postgres://postgres:postgres@localhost:5432/test_db) with migrations
//!   applied

use std::collections::HashSet;

use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use diesel_async::pooled_connection::AsyncDieselConnectionManager;
use uuid::Uuid;

use backend::db::database::DBPool;
use backend::db::schema::users;
use backend::models::permission::{NewPermission, NewRolePermissionLink, RolePermissionItem};
use backend::models::role::NewRole;
use backend::models::user_role::NewUserRole;
use backend::repositories::permissions_repository::PermissionsRepository;
use backend::repositories::roles_repository::{
    IRoleRepository, RoleCreateOutcome, RoleDestroyOutcome, RoleLinksReplaceOutcome,
    RoleUpdateOutcome, RolesRepository,
};
use backend::repositories::traits::permissions_trait::IPermissionRepository;

fn database_url() -> String {
    std::env::var("DATABASE_URL_TEST")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/test_db".to_string())
}

fn pool() -> DBPool {
    let manager =
        AsyncDieselConnectionManager::<diesel_async::AsyncPgConnection>::new(database_url());
    deadpool::managed::Pool::builder(manager)
        .max_size(2)
        .build()
        .expect("Failed to create pool")
}

/// The existing permission for `code`, or a fresh one owned by this test.
async fn permission_for_code(
    permissions: &PermissionsRepository,
    code: &str,
    owned: &mut Vec<Uuid>,
) -> Uuid {
    match permissions
        .find_by_code(code)
        .await
        .expect("permission lookup failed")
    {
        Some(existing) => existing.id,
        None => {
            let created = permissions
                .create(&NewPermission {
                    code: code.to_string(),
                    name: format!("Holder probe {code}"),
                    description: None,
                })
                .await
                .expect("permission create failed");
            owned.push(created.id);
            created.id
        },
    }
}

async fn make_holder(pool: &DBPool, permission_ids: &[Uuid]) -> Uuid {
    let roles = RolesRepository::new(pool.clone());
    let role = roles
        .create(&NewRole {
            name: format!("test-holder-{}", Uuid::new_v4()),
            resource_type: None,
            resource_id: None,
        })
        .await
        .expect("holder role create failed");

    let mut conn = pool.get().await.expect("Failed to get connection");
    for permission_id in permission_ids {
        diesel::insert_into(backend::db::schema::roles_permissions::table)
            .values(&NewRolePermissionLink {
                role_id: role.id,
                permission_id: *permission_id,
                effect: 0,
            })
            .execute(&mut *conn)
            .await
            .expect("holder link insert failed");
    }
    role.id
}

#[actix_web::test]
async fn destroy_with_affected_users_guards_last_administrator_source() {
    let pool = pool();
    let roles = RolesRepository::new(pool.clone());
    let permissions = PermissionsRepository::new(pool.clone());
    // Unique probe codes: the holder query is parameterized by code, so
    // only this test's two holders can ever hold them, whatever the
    // canonical catalog other suites seeded into the shared database.
    let suffix = Uuid::new_v4().simple();
    let codes = vec![
        format!("test:holder:read:{suffix}"),
        format!("test:holder:update:{suffix}"),
    ];

    let mut owned_permissions: Vec<Uuid> = Vec::new();
    let mut permission_ids = Vec::new();
    for code in &codes {
        permission_ids.push(permission_for_code(&permissions, code, &mut owned_permissions).await);
    }

    let first_holder = make_holder(&pool, &permission_ids).await;
    let second_holder = make_holder(&pool, &permission_ids).await;

    let mut conn = pool.get().await.expect("Failed to get connection");
    let blind_index: Vec<u8> = Uuid::new_v4().into_bytes().repeat(2);
    let user_id: Uuid = diesel::insert_into(users::table)
        .values((
            users::email_blind_index.eq(blind_index),
            users::email_encrypted.eq(vec![9u8; 16]),
            users::encryption_key_version.eq(1),
            users::encrypted_password.eq("fixture-password-hash"),
        ))
        .returning(users::id)
        .get_result(&mut *conn)
        .await
        .expect("user insert failed");
    diesel::insert_into(backend::db::schema::users_roles::table)
        .values(&NewUserRole {
            user_id,
            role_id: first_holder,
        })
        .execute(&mut *conn)
        .await
        .expect("user role insert failed");
    drop(conn);

    // Deleting one of two holders succeeds and reports the assigned user.
    let outcome = roles
        .destroy_with_affected_users(&first_holder, &codes, "admin", "customer")
        .await
        .expect("destroy first holder failed");
    assert_eq!(
        outcome,
        RoleDestroyOutcome::Deleted {
            affected_user_ids: vec![user_id]
        }
    );

    // Deleting the last holder of the probe codes is refused.
    let outcome = roles
        .destroy_with_affected_users(&second_holder, &codes, "admin", "customer")
        .await
        .expect("destroy last holder failed");
    assert_eq!(outcome, RoleDestroyOutcome::LastAdministratorSource);
    assert!(
        roles.find(&second_holder).await.is_ok(),
        "the last administrator source survives"
    );

    // A missing role reports NotFound.
    let outcome = roles
        .destroy_with_affected_users(&Uuid::new_v4(), &codes, "admin", "customer")
        .await
        .expect("destroy missing failed");
    assert_eq!(outcome, RoleDestroyOutcome::NotFound);

    // The protected names are refused inside the same transaction, on the
    // locked row name.
    if let Some(admin) = roles
        .find_administrator_role()
        .await
        .expect("administrator role read failed")
    {
        let outcome = roles
            .destroy_with_affected_users(&admin.id, &codes, "admin", "customer")
            .await
            .expect("destroy administrator role failed");
        assert_eq!(outcome, RoleDestroyOutcome::AdministratorRole);
    }
    let default_probe = roles
        .create(&NewRole {
            name: format!("test-default-{}", Uuid::new_v4().simple()),
            resource_type: None,
            resource_id: None,
        })
        .await
        .expect("default probe create failed");
    let outcome = roles
        .destroy_with_affected_users(
            &default_probe.id,
            &codes,
            "admin",
            &default_probe.name.clone(),
        )
        .await
        .expect("destroy default probe failed");
    assert_eq!(outcome, RoleDestroyOutcome::DefaultRole);
    roles
        .destroy(&default_probe.id)
        .await
        .expect("default probe cleanup failed");

    let mut conn = pool.get().await.expect("Failed to get connection");
    diesel::delete(users::table.find(user_id))
        .execute(&mut *conn)
        .await
        .expect("user cleanup failed");
    roles
        .destroy(&second_holder)
        .await
        .expect("holder cleanup failed");
    for permission_id in &owned_permissions {
        permissions
            .destroy(permission_id)
            .await
            .expect("permission cleanup failed");
    }
}

#[actix_web::test]
async fn database_refuses_a_second_role_with_the_same_name_in_any_scope() {
    let pool = pool();
    let roles = RolesRepository::new(pool.clone());
    let name = format!("test-name-{}", Uuid::new_v4().simple());

    let first = roles
        .create(&NewRole {
            name: name.clone(),
            resource_type: None,
            resource_id: None,
        })
        .await
        .expect("first role create failed");

    // The name answers exactly one role, in any scope: the database
    // itself refuses the scoped namesake, not only the guarded API path.
    let second = roles
        .create(&NewRole {
            name: name.clone(),
            resource_type: Some("users".to_string()),
            resource_id: Some(Uuid::new_v4()),
        })
        .await;
    if let Ok(namesake) = &second {
        roles
            .destroy(&namesake.id)
            .await
            .expect("namesake cleanup failed");
    }
    assert!(
        second.is_err(),
        "a second role with the same name must be refused by the database"
    );

    roles.destroy(&first.id).await.expect("cleanup failed");
}

#[actix_web::test]
async fn create_if_name_free_refuses_a_taken_name() {
    let pool = pool();
    let roles = RolesRepository::new(pool.clone());
    let name = format!("test-guard-{}", Uuid::new_v4());

    let created_id = match roles
        .create_if_name_free(&NewRole {
            name: name.clone(),
            resource_type: None,
            resource_id: None,
        })
        .await
        .expect("first create failed")
    {
        RoleCreateOutcome::Created(role) => {
            assert_eq!(role.name, name);
            role.id
        },
        other => panic!("the first create must insert, got {other:?}"),
    };

    let refused = roles
        .create_if_name_free(&NewRole {
            name: name.clone(),
            resource_type: None,
            resource_id: None,
        })
        .await
        .expect("second create failed");
    assert!(matches!(refused, RoleCreateOutcome::NameTaken));

    roles.destroy(&created_id).await.expect("cleanup failed");
}

async fn probe_codes(
    permissions: &PermissionsRepository,
    owned: &mut Vec<Uuid>,
) -> (Vec<String>, Vec<Uuid>) {
    let suffix = Uuid::new_v4().simple();
    let codes = vec![
        format!("test:holder:read:{suffix}"),
        format!("test:holder:update:{suffix}"),
    ];
    let mut permission_ids = Vec::new();
    for code in &codes {
        permission_ids.push(permission_for_code(permissions, code, owned).await);
    }
    (codes, permission_ids)
}

#[actix_web::test]
async fn update_guarded_refuses_scoping_away_the_last_administrator_source() {
    let pool = pool();
    let roles = RolesRepository::new(pool.clone());
    let permissions = PermissionsRepository::new(pool.clone());
    let mut owned_permissions: Vec<Uuid> = Vec::new();
    let (codes, permission_ids) = probe_codes(&permissions, &mut owned_permissions).await;

    let holder = make_holder(&pool, &permission_ids).await;
    let holder_name = roles.find(&holder).await.expect("holder read failed").name;

    // Scoping the only holder empties the class level sources at once.
    let outcome = roles
        .update_guarded(
            &holder,
            &NewRole {
                name: holder_name.clone(),
                resource_type: Some("users".to_string()),
                resource_id: Some(Uuid::new_v4()),
            },
            &codes,
            &HashSet::new(),
        )
        .await
        .expect("scoped update failed");
    assert!(matches!(
        outcome,
        RoleUpdateOutcome::LastAdministratorSource
    ));
    let survived = roles.find(&holder).await.expect("holder read failed");
    assert!(
        survived.resource_type.is_none(),
        "the last administrator source stays class level"
    );

    // A rename onto a name another role holds is refused in the same check.
    let other = make_holder(&pool, &[]).await;
    let outcome = roles
        .update_guarded(
            &other,
            &NewRole {
                name: holder_name.clone(),
                resource_type: None,
                resource_id: None,
            },
            &codes,
            &HashSet::new(),
        )
        .await
        .expect("rename update failed");
    assert!(matches!(outcome, RoleUpdateOutcome::NameTaken));

    // Unscoping promotes the links: an actor that does not hold them is
    // refused, an actor that holds them succeeds.
    let scoped_name = format!("test-scoped-{}", Uuid::new_v4().simple());
    let scoped = roles
        .create(&NewRole {
            name: scoped_name.clone(),
            resource_type: Some("users".to_string()),
            resource_id: Some(Uuid::new_v4()),
        })
        .await
        .expect("scoped create failed");
    {
        // A catalog code, so the expansion the escalation check answers to
        // actually carries it (probe codes expand to nothing, fail closed).
        let users_read =
            permission_for_code(&permissions, "users:read", &mut owned_permissions).await;
        let mut conn = pool.get().await.expect("Failed to get connection");
        diesel::insert_into(backend::db::schema::roles_permissions::table)
            .values(&NewRolePermissionLink {
                role_id: scoped.id,
                permission_id: users_read,
                effect: 0,
            })
            .execute(&mut *conn)
            .await
            .expect("scoped link insert failed");
    }
    let unscoped = NewRole {
        name: scoped_name,
        resource_type: None,
        resource_id: None,
    };
    let outcome = roles
        .update_guarded(&scoped.id, &unscoped, &codes, &HashSet::new())
        .await
        .expect("unscoped update failed");
    assert!(matches!(outcome, RoleUpdateOutcome::Escalation));

    let mut actor_allow: HashSet<String> = codes.iter().cloned().collect();
    actor_allow.insert("users:read".to_string());
    let outcome = roles
        .update_guarded(&scoped.id, &unscoped, &codes, &actor_allow)
        .await
        .expect("unscoped update failed");
    assert!(matches!(outcome, RoleUpdateOutcome::Updated(_)));

    // A protected current name cannot be renamed, under the lock too: the
    // canonical administrator row seeded by the migrations carries it.
    let admin = roles
        .find_administrator_role()
        .await
        .expect("administrator role read failed")
        .expect("canonical administrator role seeded by the migrations");
    let outcome = roles
        .update_guarded(
            &admin.id,
            &NewRole {
                name: format!("test-renamed-{}", Uuid::new_v4().simple()),
                resource_type: None,
                resource_id: None,
            },
            &codes,
            &actor_allow,
        )
        .await
        .expect("protected rename failed");
    assert!(matches!(outcome, RoleUpdateOutcome::ProtectedName));

    let outcome = roles
        .update_guarded(&Uuid::new_v4(), &unscoped, &codes, &actor_allow)
        .await
        .expect("missing update failed");
    assert!(matches!(outcome, RoleUpdateOutcome::NotFound));

    roles.destroy(&holder).await.expect("holder cleanup failed");
    roles.destroy(&other).await.expect("other cleanup failed");
    roles
        .destroy(&scoped.id)
        .await
        .expect("scoped cleanup failed");
    for permission_id in &owned_permissions {
        permissions
            .destroy(permission_id)
            .await
            .expect("permission cleanup failed");
    }
}

#[actix_web::test]
async fn replace_permission_links_guarded_refuses_to_empty_the_last_source() {
    let pool = pool();
    let roles = RolesRepository::new(pool.clone());
    let permissions = PermissionsRepository::new(pool.clone());
    let mut owned_permissions: Vec<Uuid> = Vec::new();
    let (codes, permission_ids) = probe_codes(&permissions, &mut owned_permissions).await;
    let extra_code = format!("test:extra:read:{}", Uuid::new_v4().simple());
    permission_for_code(&permissions, &extra_code, &mut owned_permissions).await;

    let first_holder = make_holder(&pool, &permission_ids).await;
    let second_holder = make_holder(&pool, &permission_ids).await;

    let replacement = vec![RolePermissionItem {
        code: extra_code.clone(),
        effect: 0,
    }];
    let actor_allow: HashSet<String> = [extra_code.clone()].into_iter().collect();

    let outcome = roles
        .replace_permission_links_guarded(&first_holder, &replacement, &codes, &actor_allow)
        .await
        .expect("first replacement failed");
    assert_eq!(outcome, RoleLinksReplaceOutcome::Replaced(1));

    // The second holder is now the last source: stripping its codes is
    // refused and its links stay untouched.
    let outcome = roles
        .replace_permission_links_guarded(&second_holder, &replacement, &codes, &actor_allow)
        .await
        .expect("second replacement failed");
    assert_eq!(outcome, RoleLinksReplaceOutcome::LastAdministratorSource);
    let surviving_codes: Vec<String> = roles
        .list_permission_links(&second_holder)
        .await
        .expect("surviving links read failed")
        .into_iter()
        .map(|link| link.code)
        .collect();
    for code in &codes {
        assert!(
            surviving_codes.contains(code),
            "the last source keeps its {code} link"
        );
    }

    // A code that does not resolve refuses the whole replacement. The
    // target is a role outside the holder set, so the survival guard
    // passes and the catalog refusal is the one that answers.
    let other = make_holder(&pool, &[]).await;
    let unknown_code = format!("test:unknown:{}", Uuid::new_v4().simple());
    let outcome = roles
        .replace_permission_links_guarded(
            &other,
            &[RolePermissionItem {
                code: unknown_code.clone(),
                effect: 0,
            }],
            &codes,
            &HashSet::from([unknown_code]),
        )
        .await
        .expect("unknown replacement failed");
    assert_eq!(outcome, RoleLinksReplaceOutcome::UnknownCode);
    roles.destroy(&other).await.expect("other cleanup failed");

    let outcome = roles
        .replace_permission_links_guarded(&Uuid::new_v4(), &replacement, &codes, &actor_allow)
        .await
        .expect("missing replacement failed");
    assert_eq!(outcome, RoleLinksReplaceOutcome::NotFound);

    roles
        .destroy(&first_holder)
        .await
        .expect("first holder cleanup failed");
    roles
        .destroy(&second_holder)
        .await
        .expect("second holder cleanup failed");
    for permission_id in &owned_permissions {
        permissions
            .destroy(permission_id)
            .await
            .expect("permission cleanup failed");
    }
}
