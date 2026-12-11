//! Integration tests for the rbac grants data access (`get_user_grants` and
//! `user_ids_holding_all_codes`).
//!
//! Prerequisites:
//! - Postgres running at DATABASE_URL_TEST (default below)
//! - Migrations applied: `diesel migration run --database-url $DATABASE_URL_TEST`
//!
//! The canonical catalog is seeded through the lib service; users and role
//! assignments are created with direct SQL so the assertions stay independent
//! from the seed binary.

use deadpool::managed::Pool;
use diesel::prelude::*;
use diesel_async::pooled_connection::AsyncDieselConnectionManager;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use backend::db::schema::users;
use backend::repositories::traits::users_trait::IUserRepository;
use backend::repositories::users_repository::UsersRepository;
use backend::services::rbac_catalog_service;

/// Serializes the shared catalog seed across parallel tests.
static CATALOG_SEED_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct TestDb {
    pool: Pool<AsyncDieselConnectionManager<AsyncPgConnection>>,
}

impl TestDb {
    async fn new() -> Self {
        let database_url = TestDb::database_url();
        let manager = AsyncDieselConnectionManager::<AsyncPgConnection>::new(database_url);
        let pool = Pool::builder(manager)
            .max_size(4)
            .build()
            .expect("Failed to create pool");
        Self { pool }
    }

    fn pool(&self) -> &Pool<AsyncDieselConnectionManager<AsyncPgConnection>> {
        &self.pool
    }

    fn database_url() -> String {
        std::env::var("DATABASE_URL_TEST")
            .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/test_db".to_string())
    }
}

/// Seeds the canonical catalog (idempotent, serialized against other tests).
fn ensure_catalog_seeded() {
    let _guard = CATALOG_SEED_MUTEX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut conn = diesel::PgConnection::establish(&TestDb::database_url())
        .expect("Failed to connect for the catalog seed");
    rbac_catalog_service::ensure_canonical_catalog(&mut conn).expect("catalog seed run failed");
}

/// Returns the id of a canonical role, serialized against the shared seed.
fn canonical_role_id(role_name: &str) -> Uuid {
    let _guard = CATALOG_SEED_MUTEX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut conn = diesel::PgConnection::establish(&TestDb::database_url())
        .expect("Failed to connect for the role lookup");
    rbac_catalog_service::ensure_role(&mut conn, role_name, None, None)
        .expect("canonical role lookup failed")
}

/// Inserts a bare user row and binds the given role id when provided.
async fn create_user(db: &TestDb, role_id: Option<Uuid>) -> Uuid {
    let mut conn = db.pool().get().await.expect("Failed to get connection");

    // The email is protected with the real security service: the admin user
    // list decrypts every user of the database, so a fake payload would break
    // the read of the other tests.
    let config = backend::config::test_config::test_config();
    let security = backend::security::SecurityService::from_config(&config)
        .expect("failed to build the security service");
    let email = format!("{}@example.com", Uuid::new_v4());
    let protected_email = security
        .protect_email(&email)
        .expect("email protection failed");

    let user_id: Uuid = diesel::insert_into(users::table)
        .values((
            users::email_blind_index.eq(&protected_email.blind_index),
            users::email_encrypted.eq(&protected_email.encrypted),
            users::encryption_key_version.eq(protected_email.key_version),
            users::encrypted_password.eq("fixture-password-hash"),
            users::confirmed_at.eq(Some(time::OffsetDateTime::now_utc())),
        ))
        .returning(users::id)
        .get_result(&mut *conn)
        .await
        .expect("user insert failed");

    if let Some(role_id) = role_id {
        diesel::insert_into(backend::db::schema::users_roles::table)
            .values((
                backend::db::schema::users_roles::user_id.eq(user_id),
                backend::db::schema::users_roles::role_id.eq(role_id),
            ))
            .execute(&mut *conn)
            .await
            .expect("user role insert failed");
    }

    user_id
}

/// The manager role must yield exactly its canonical five allow grants.
#[actix_web::test]
async fn manager_user_gets_five_allow_grants() {
    let db = TestDb::new().await;
    ensure_catalog_seeded();

    let manager_role_id = canonical_role_id("manager");
    let user_id = create_user(&db, Some(manager_role_id)).await;

    let repo = UsersRepository::new(db.pool().clone());
    let grants = repo
        .get_user_grants(&user_id, 15 * 60)
        .await
        .expect("get_user_grants failed");

    assert_eq!(
        grants.len(),
        5,
        "manager holds exactly five canonical links"
    );
    for grant in grants {
        assert_eq!(grant.role_name, "manager");
        assert_eq!(grant.resource_type, None, "manager is unscoped");
        assert_eq!(grant.resource_id, None);
        assert_eq!(grant.effect, Some(0), "seeded links are allow");
        assert!(grant.permission_code.is_some());
    }
}

/// A user with no role assignment holds no grants at all.
#[actix_web::test]
async fn user_without_roles_gets_no_grants() {
    let db = TestDb::new().await;
    ensure_catalog_seeded();

    let user_id = create_user(&db, None).await;

    let repo = UsersRepository::new(db.pool().clone());
    let grants = repo
        .get_user_grants(&user_id, 15 * 60)
        .await
        .expect("get_user_grants failed");

    assert!(grants.is_empty(), "user without roles must hold no grants");
}

/// Only users holding both administrator codes appear in the holders query.
#[actix_web::test]
async fn holders_of_administrator_codes_include_admin_user() {
    let db = TestDb::new().await;
    ensure_catalog_seeded();

    let admin_role_id = canonical_role_id("admin");
    let user_id = create_user(&db, Some(admin_role_id)).await;

    let repo = UsersRepository::new(db.pool().clone());
    let admin_codes = ["roles:read".to_string(), "roles:update".to_string()];
    let holders = repo
        .user_ids_holding_all_codes(&admin_codes)
        .await
        .expect("user_ids_holding_all_codes failed");

    assert!(
        holders.contains(&user_id),
        "admin role holder must satisfy both administrator codes"
    );
}

/// A role carrying the given scope, linked to every code in `codes`.
async fn scoped_role_with_codes(
    db: &TestDb,
    resource_type: &str,
    resource_id: Option<Uuid>,
    codes: &[String],
) -> Uuid {
    use backend::db::schema::{permissions, roles, roles_permissions};

    let mut conn = db.pool().get().await.expect("Failed to get connection");
    let role_id: Uuid = diesel::insert_into(roles::table)
        .values(backend::models::role::NewRole {
            name: format!("scoped-{}-{}", resource_type, Uuid::new_v4()),
            resource_type: Some(resource_type.to_string()),
            resource_id,
        })
        .returning(roles::id)
        .get_result(&mut *conn)
        .await
        .expect("scoped role insert failed");

    for code in codes {
        let permission_id: Uuid = permissions::table
            .select(permissions::id)
            .filter(permissions::code.eq(code))
            .first(&mut *conn)
            .await
            .expect("permission lookup failed");
        diesel::insert_into(roles_permissions::table)
            .values((
                roles_permissions::role_id.eq(role_id),
                roles_permissions::permission_id.eq(permission_id),
                roles_permissions::effect.eq(0),
                roles_permissions::created_at.eq(time::OffsetDateTime::now_utc()),
            ))
            .execute(&mut *conn)
            .await
            .expect("permission link insert failed");
    }

    role_id
}

/// Only class-level (unscoped) roles count as administrator sources: a
/// role scoped to one user, or to self, grants nothing at class level.
#[actix_web::test]
async fn scoped_roles_do_not_count_as_class_level_holders() {
    let db = TestDb::new().await;
    ensure_catalog_seeded();

    let repo = UsersRepository::new(db.pool().clone());
    use backend::repositories::traits::roles_trait::IRoleRepository;

    let roles_repo =
        backend::repositories::roles_repository::RolesRepository::new(db.pool().clone());
    let admin_codes = ["roles:read".to_string(), "roles:update".to_string()];

    let target = create_user(&db, None).await;
    let instance_scoped = scoped_role_with_codes(&db, "users", Some(target), &admin_codes).await;
    let self_scoped = scoped_role_with_codes(&db, "user", None, &admin_codes).await;
    let holder_instance = create_user(&db, Some(instance_scoped)).await;
    let holder_self = create_user(&db, Some(self_scoped)).await;

    let holders = repo
        .user_ids_holding_all_codes(&admin_codes)
        .await
        .expect("user_ids_holding_all_codes failed");
    assert!(
        !holders.contains(&holder_instance),
        "an instance-scoped holder is not a class-level administrator"
    );
    assert!(
        !holders.contains(&holder_self),
        "a self-scoped holder is not a class-level administrator"
    );

    let role_ids = roles_repo
        .role_ids_holding_all_codes(&admin_codes)
        .await
        .expect("role_ids_holding_all_codes failed");
    assert!(!role_ids.contains(&instance_scoped));
    assert!(!role_ids.contains(&self_scoped));

    let allow = repo
        .role_allow_codes(&instance_scoped)
        .await
        .expect("role_allow_codes failed");
    assert!(
        allow.is_empty(),
        "a scoped role contributes no class-level allow codes: {allow:?}"
    );
}
