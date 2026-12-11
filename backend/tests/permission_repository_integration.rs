//! Integration tests for the permission repository against a real Postgres.
//!
//! Prerequisites:
//! - Postgres at DATABASE_URL_TEST (default:
//!   postgres://postgres:postgres@localhost:5432/test_db) with migrations
//!   applied
//!
//! Every subject is written with a unique code/name and removed by id, so
//! the suites can run against a shared database.

use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use diesel_async::pooled_connection::AsyncDieselConnectionManager;
use uuid::Uuid;

use backend::db::database::DBPool;
use backend::db::schema::roles_permissions;
use backend::models::permission::{NewPermission, NewRolePermissionLink};
use backend::models::role::NewRole;
use backend::repositories::permissions_repository::{
    IPermissionRepository, PermissionDestroyOutcome, PermissionsRepository,
};
use backend::repositories::roles_repository::{IRoleRepository, RolesRepository};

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

#[actix_web::test]
async fn destroy_if_unlinked_refuses_linked_and_deletes_unlinked() {
    let pool = pool();
    let permissions = PermissionsRepository::new(pool.clone());
    let roles = RolesRepository::new(pool.clone());

    let permission = permissions
        .create(&NewPermission {
            code: format!("test:{}", Uuid::new_v4().simple()),
            name: format!("Test {}", Uuid::new_v4().simple()),
            description: None,
        })
        .await
        .expect("permission create failed");
    let role = roles
        .create(&NewRole {
            name: format!("test-role-{}", Uuid::new_v4()),
            resource_type: None,
            resource_id: None,
        })
        .await
        .expect("role create failed");

    {
        let mut conn = pool.get().await.expect("Failed to get connection");
        diesel::insert_into(roles_permissions::table)
            .values(&NewRolePermissionLink {
                role_id: role.id,
                permission_id: permission.id,
                effect: 1,
            })
            .execute(&mut *conn)
            .await
            .expect("link insert failed");
    }

    let linked_outcome = permissions
        .destroy_if_unlinked(&permission.id)
        .await
        .expect("destroy_if_unlinked failed");
    assert_eq!(
        linked_outcome,
        PermissionDestroyOutcome::StillLinked,
        "a linked permission refuses deletion"
    );
    assert!(
        permissions.find(&permission.id).await.is_ok(),
        "the permission survives a refused deletion"
    );

    {
        let mut conn = pool.get().await.expect("Failed to get connection");
        diesel::delete(
            roles_permissions::table.filter(roles_permissions::permission_id.eq(permission.id)),
        )
        .execute(&mut *conn)
        .await
        .expect("link removal failed");
    }

    let deleted_outcome = permissions
        .destroy_if_unlinked(&permission.id)
        .await
        .expect("destroy_if_unlinked failed");
    assert_eq!(deleted_outcome, PermissionDestroyOutcome::Deleted);
    assert!(
        permissions.find(&permission.id).await.is_err(),
        "the permission is gone after deletion"
    );

    let missing_outcome = permissions
        .destroy_if_unlinked(&permission.id)
        .await
        .expect("destroy_if_unlinked failed");
    assert_eq!(missing_outcome, PermissionDestroyOutcome::NotFound);

    roles.destroy(&role.id).await.expect("role cleanup failed");
}
