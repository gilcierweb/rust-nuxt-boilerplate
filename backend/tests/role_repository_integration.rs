//! Integration tests for the transactional role deletion against a real
//! Postgres: the administrator-survival guard, the affected-user snapshot
//! and the delete itself are one transaction, so a concurrent assignment
//! cannot slip a user past the revocation list.
//!
//! Prerequisites:
//! - Postgres at DATABASE_URL_TEST (default:
//!   postgres://postgres:postgres@localhost:5432/test_db) with migrations
//!   applied

use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use diesel_async::pooled_connection::AsyncDieselConnectionManager;
use uuid::Uuid;

use backend::db::database::DBPool;
use backend::db::schema::users;
use backend::models::permission::{NewPermission, NewRolePermissionLink};
use backend::models::role::NewRole;
use backend::models::user_role::NewUserRole;
use backend::repositories::permissions_repository::PermissionsRepository;
use backend::repositories::roles_repository::{
    IRoleRepository, RoleDestroyOutcome, RolesRepository,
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
        .destroy_with_affected_users(&first_holder, &codes)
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
        .destroy_with_affected_users(&second_holder, &codes)
        .await
        .expect("destroy last holder failed");
    assert_eq!(outcome, RoleDestroyOutcome::LastAdministratorSource);
    assert!(
        roles.find(&second_holder).await.is_ok(),
        "the last administrator source survives"
    );

    // A missing role reports NotFound.
    let outcome = roles
        .destroy_with_affected_users(&Uuid::new_v4(), &codes)
        .await
        .expect("destroy missing failed");
    assert_eq!(outcome, RoleDestroyOutcome::NotFound);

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
