//! Integration tests of the role permissions endpoints and of the delete
//! guards of the role catalog.
//!
//! The stack is the production one: `JwtAuth` loads the grants of the subject
//! from the database on every request, so a link change is visible on the very
//! next request, which is what the "next login" assertions rely on.
//!
//! Prerequisites:
//! - Postgres running at DATABASE_URL_TEST
//! - Migrations applied: `diesel migration run --database-url $DATABASE_URL_TEST`
//!
//! The canonical catalog is seeded from the lib service. The manager role is
//! the fixture of the replace tests: every test rewrites it, so they run one at
//! a time (`--test-threads=1`) and the next seed run restores the canonical
//! links.

use std::sync::Arc;
use std::sync::Mutex;

use actix_web::body::to_bytes;
use actix_web::http::StatusCode;
use actix_web::{App, test, web};
use deadpool::managed::Pool;
use deadpool_redis::{Config as RedisConfig, Runtime};
use diesel::Connection;
use diesel_async::pooled_connection::AsyncDieselConnectionManager;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde_json::Value;
use uuid::Uuid;

use backend::config::test_config::test_config;
use backend::controllers::{audit_logs_controller, roles_controller};
use backend::middleware::auth::{JwtAuth, JwtAuthConfig, create_token};
use backend::middleware::require_admin_middleware::RequireAdminDomain;
use backend::repositories::AppContainer;
use backend::services::rbac_catalog_service;
use diesel::prelude::*;

/// Serializes the shared catalog seed across the parallel tests.
static CATALOG_SEED_MUTEX: Mutex<()> = Mutex::new(());

struct TestDb {
    pool: Pool<AsyncDieselConnectionManager<AsyncPgConnection>>,
}

impl TestDb {
    async fn new() -> Self {
        let database_url = database_url();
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
}

fn database_url() -> String {
    std::env::var("DATABASE_URL_TEST")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/test_db".to_string())
}

fn redis_pool() -> deadpool_redis::Pool {
    let redis_url =
        std::env::var("REDIS_URL_TEST").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
    let mut cfg = RedisConfig::from_url(&redis_url);
    cfg.pool = Some(deadpool_redis::PoolConfig::new(5));
    cfg.create_pool(Some(Runtime::Tokio1))
        .expect("Failed to create Redis pool")
}

/// Seeds the canonical catalog (idempotent, serialized against other tests).
fn seed_catalog() {
    let _guard = CATALOG_SEED_MUTEX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut conn = diesel::PgConnection::establish(&database_url())
        .expect("Failed to connect for the catalog seed");
    rbac_catalog_service::ensure_canonical_catalog(&mut conn).expect("catalog seed run failed");
}

/// Creates a subject and assigns the given role ids to it.
///
/// The email is protected with the shared test keys: the member list decrypts
/// every email it returns, so a fake payload would break the read.
async fn subject_with_role_ids(db: &TestDb, role_ids: &[Uuid]) -> Uuid {
    let mut conn = db.pool().get().await.expect("Failed to get connection");

    let config = test_config();
    let security = backend::security::SecurityService::from_config(&config)
        .expect("failed to build the security service");
    let email = format!("{}@example.com", Uuid::new_v4());
    let protected_email = security
        .protect_email(&email)
        .expect("email protection failed");

    let user_id: Uuid = diesel::insert_into(backend::db::schema::users::table)
        .values((
            backend::db::schema::users::email_blind_index.eq(&protected_email.blind_index),
            backend::db::schema::users::email_encrypted.eq(&protected_email.encrypted),
            backend::db::schema::users::encryption_key_version.eq(protected_email.key_version),
            backend::db::schema::users::encrypted_password.eq("fixture-password-hash"),
            backend::db::schema::users::confirmed_at.eq(Some(time::OffsetDateTime::now_utc())),
        ))
        .returning(backend::db::schema::users::id)
        .get_result(&mut *conn)
        .await
        .expect("user insert failed");

    for role_id in role_ids {
        diesel::insert_into(backend::db::schema::users_roles::table)
            .values((
                backend::db::schema::users_roles::user_id.eq(user_id),
                backend::db::schema::users_roles::role_id.eq(*role_id),
            ))
            .execute(&mut *conn)
            .await
            .expect("user role insert failed");
    }

    user_id
}

/// Creates a subject holding one role, by id.
async fn subject_with_role_id(db: &TestDb, role_id: Uuid) -> Uuid {
    subject_with_role_ids(db, &[role_id]).await
}

/// Creates a subject and assigns the given canonical roles to it.
async fn subject_with_roles(db: &TestDb, roles: &[&str]) -> Uuid {
    let mut role_ids = Vec::with_capacity(roles.len());
    for role_name in roles {
        role_ids.push(role_id(db, role_name).await);
    }
    subject_with_role_ids(db, &role_ids).await
}

/// The production admin stack, backed by the test database.
macro_rules! admin_app {
    ($db:expr) => {{
        let config = Arc::new(test_config());
        let redis = redis_pool();

        let container = web::Data::new(AppContainer::new(
            $db.pool().clone(),
            redis,
            (*config).clone(),
        ));

        test::init_service(
            App::new().app_data(container).service(
                web::scope("/admin")
                    // The production order: JwtAuth is the outermost layer, so
                    // the ability is attached before the domain gate asks for it.
                    .wrap(RequireAdminDomain::new())
                    .wrap(JwtAuth::new(JwtAuthConfig::new(vec![])))
                    .configure(roles_controller::config)
                    .configure(audit_logs_controller::config),
            ),
        )
        .await
    }};
}

/// A bearer token for the subject.
fn bearer(config: &backend::config::AppConfig, subject: Uuid) -> String {
    create_token(
        subject,
        Uuid::new_v4(),
        1,
        &config.jwt_secret,
        3600,
        &config.jwt_audience,
    )
    .expect("failed to mint the test token")
}

fn authorized(request: actix_web::test::TestRequest, token: &str) -> actix_web::test::TestRequest {
    request.insert_header((
        actix_web::http::header::AUTHORIZATION,
        format!("Bearer {token}"),
    ))
}

/// The id of a canonical role.
async fn role_id(db: &TestDb, name: &str) -> Uuid {
    let mut conn = db.pool().get().await.expect("Failed to get connection");

    #[derive(diesel::QueryableByName)]
    struct IdRow {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        id: Uuid,
    }

    diesel::sql_query("SELECT id FROM roles WHERE name = $1 ORDER BY created_at LIMIT 1")
        .bind::<diesel::sql_types::Text, _>(name)
        .get_result::<IdRow>(&mut *conn)
        .await
        .unwrap_or_else(|error| panic!("role lookup failed for {name}: {error}"))
        .id
}

/// A role created by the test itself, free to be deleted.
async fn scratch_role(db: &TestDb) -> Uuid {
    let mut conn = db.pool().get().await.expect("Failed to get connection");

    #[derive(diesel::QueryableByName)]
    struct IdRow {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        id: Uuid,
    }

    diesel::sql_query(
        "INSERT INTO roles (id, name, resource_type, resource_id, created_at, updated_at) \
         VALUES (gen_random_uuid(), $1, NULL, NULL, NOW(), NOW()) RETURNING id",
    )
    .bind::<diesel::sql_types::Text, _>(format!("scratch-{}", Uuid::new_v4()))
    .get_result::<IdRow>(&mut *conn)
    .await
    .expect("scratch role insert failed")
    .id
}

async fn body_json(response: actix_web::dev::ServiceResponse) -> Value {
    let bytes = to_bytes(response.into_body()).await.expect("body read");
    serde_json::from_slice(&bytes).expect("valid json body")
}

fn codes(payload: &Value) -> Vec<String> {
    payload["permissions"]
        .as_array()
        .expect("the permissions array")
        .iter()
        .map(|item| item["code"].as_str().expect("a code").to_string())
        .collect()
}

/// Converges the links of a canonical role to the seeded set: a link outside the
/// canonical set is removed, so the assertions of this file do not depend on
/// what an earlier run left behind.
async fn converge_canonical_links(db: &TestDb, role_name: &str, codes: &[&str]) {
    let mut conn = db.pool().get().await.expect("Failed to get connection");

    diesel::sql_query(
        "DELETE FROM roles_permissions          WHERE role_id = (SELECT id FROM roles WHERE name = $1)            AND permission_id NOT IN (SELECT id FROM permissions WHERE code = ANY($2))",
    )
    .bind::<diesel::sql_types::Text, _>(role_name)
    .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(
        &codes.iter().map(|code| (*code).to_string()).collect::<Vec<_>>(),
    )
    .execute(&mut *conn)
    .await
    .expect("link convergence failed");

    for code in codes {
        diesel::sql_query(
            "INSERT INTO roles_permissions (role_id, permission_id, effect, created_at) \
             SELECT r.id, p.id, 0, NOW() FROM roles r, permissions p \
             WHERE r.name = $1 AND p.code = $2 \
             ON CONFLICT DO NOTHING",
        )
        .bind::<diesel::sql_types::Text, _>(role_name)
        .bind::<diesel::sql_types::Text, _>(*code)
        .execute(&mut *conn)
        .await
        .expect("link convergence failed");
    }
}

#[actix_web::test]
async fn get_returns_the_seeded_links_of_the_role() {
    seed_catalog();
    let db = TestDb::new().await;
    converge_canonical_links(
        &db,
        "manager",
        &[
            "users:read",
            "users:create",
            "users:update",
            "roles:read",
            "audit_logs:read",
        ],
    )
    .await;
    let subject = subject_with_roles(&db, &["admin"]).await;
    let app = admin_app!(&db);
    let config = test_config();
    let manager = role_id(&db, "manager").await;

    let req = authorized(
        test::TestRequest::get().uri(format!("/admin/roles/{manager}/permissions").as_str()),
        &bearer(&config, subject),
    )
    .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let payload = body_json(resp).await;
    let mut listed = codes(&payload);
    listed.sort();
    assert_eq!(
        listed,
        vec![
            "audit_logs:read".to_string(),
            "roles:read".to_string(),
            "users:create".to_string(),
            "users:read".to_string(),
            "users:update".to_string(),
        ],
        "the manager holds its five canonical links"
    );
    assert!(
        payload["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["effect"] == 0),
        "seeded links are allow"
    );
}

/// A role created by the test itself, holding the given links, free to be
/// rewritten without touching a canonical role.
async fn probe_role_with_links(db: &TestDb, codes: &[&str]) -> Uuid {
    let mut conn = db.pool().get().await.expect("Failed to get connection");

    #[derive(diesel::QueryableByName)]
    struct IdRow {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        id: Uuid,
    }

    let name = format!("probe-{}", Uuid::new_v4());
    let role = diesel::sql_query(
        "INSERT INTO roles (id, name, resource_type, resource_id, created_at, updated_at) \
         VALUES (gen_random_uuid(), $1, NULL, NULL, NOW(), NOW()) RETURNING id",
    )
    .bind::<diesel::sql_types::Text, _>(&name)
    .get_result::<IdRow>(&mut *conn)
    .await
    .expect("probe role insert failed")
    .id;

    for code in codes {
        diesel::sql_query(
            "INSERT INTO roles_permissions (role_id, permission_id, effect, created_at) \
             SELECT $1, id, 0, NOW() FROM permissions WHERE code = $2",
        )
        .bind::<diesel::sql_types::Uuid, _>(role)
        .bind::<diesel::sql_types::Text, _>(*code)
        .execute(&mut *conn)
        .await
        .expect("probe link insert failed");
    }

    role
}

#[actix_web::test]
async fn put_replaces_every_link_of_the_role() {
    seed_catalog();
    let db = TestDb::new().await;
    // The editor holds the administrator codes: editing the links of a role is
    // a write over the roles resource, allowed to the admin role.
    let editor = subject_with_roles(&db, &["admin"]).await;
    // The probe holds the canonical manager set, so the rewrite is visible on a
    // subject that is not the editor.
    let probe_role = probe_role_with_links(
        &db,
        &[
            "users:read",
            "users:create",
            "users:update",
            "roles:read",
            "audit_logs:read",
        ],
    )
    .await;
    let probe_user = subject_with_role_id(&db, probe_role).await;
    let app = admin_app!(&db);
    let config = test_config();
    let token = bearer(&config, editor);

    let req = authorized(
        test::TestRequest::put()
            .uri(format!("/admin/roles/{probe_role}/permissions").as_str())
            .set_json(serde_json::json!({
                "permissions": [
                    { "code": "users:read", "effect": 0 },
                    { "code": "users:create", "effect": 0 },
                    { "code": "users:update", "effect": 0 },
                    { "code": "roles:read", "effect": 0 },
                    { "code": "profiles:read", "effect": 0 }
                ]
            })),
        &token,
    )
    .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["updated"], 5);

    let req = authorized(
        test::TestRequest::get().uri(format!("/admin/roles/{probe_role}/permissions").as_str()),
        &token,
    )
    .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut listed = codes(&body_json(resp).await);
    listed.sort();
    assert_eq!(
        listed,
        vec![
            "profiles:read".to_string(),
            "roles:read".to_string(),
            "users:create".to_string(),
            "users:read".to_string(),
            "users:update".to_string(),
        ]
    );

    // The ability is rebuilt from the grants on every request, so the probe
    // user loses the audit logs read on the very next call.
    let probe_token = bearer(&config, probe_user);
    let request = authorized(
        test::TestRequest::get().uri("/admin/audit-logs"),
        &probe_token,
    )
    .to_request();
    assert_eq!(
        test::call_service(&app, request).await.status(),
        StatusCode::FORBIDDEN,
        "the dropped link must refuse the audit logs read"
    );

    let request =
        authorized(test::TestRequest::get().uri("/admin/roles"), &probe_token).to_request();
    assert_eq!(
        test::call_service(&app, request).await.status(),
        StatusCode::OK,
        "the kept roles:read link must still list roles"
    );
}

#[actix_web::test]
async fn update_role_permissions_refuses_last_administrator_source() {
    seed_catalog();
    let db = TestDb::new().await;
    let subject = subject_with_roles(&db, &["admin"]).await;
    let app = admin_app!(&db);
    let config = test_config();
    let admin_role = role_id(&db, "admin").await;
    let token = bearer(&config, subject);

    let req = authorized(
        test::TestRequest::put()
            .uri(format!("/admin/roles/{admin_role}/permissions").as_str())
            .set_json(serde_json::json!({
                "permissions": [
                    { "code": "users:read", "effect": 0 },
                    { "code": "users:delete", "effect": 0 }
                ]
            })),
        &token,
    )
    .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "the last administrator source must survive"
    );

    let req = authorized(
        test::TestRequest::get().uri(format!("/admin/roles/{admin_role}/permissions").as_str()),
        &token,
    )
    .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        codes(&body_json(resp).await).len(),
        24,
        "a refused write leaves every link untouched"
    );
}

#[actix_web::test]
async fn put_refuses_an_unknown_effect_code_or_role() {
    seed_catalog();
    let db = TestDb::new().await;
    let subject = subject_with_roles(&db, &["admin"]).await;
    let app = admin_app!(&db);
    let config = test_config();
    let probe_role = probe_role_with_links(&db, &["users:read"]).await;
    let token = bearer(&config, subject);

    let req = authorized(
        test::TestRequest::put()
            .uri(format!("/admin/roles/{probe_role}/permissions").as_str())
            .set_json(serde_json::json!({
                "permissions": [{ "code": "users:read", "effect": 7 }]
            })),
        &token,
    )
    .to_request();
    assert_eq!(
        test::call_service(&app, req).await.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "an effect outside the model is refused before the database"
    );

    let req = authorized(
        test::TestRequest::put()
            .uri(format!("/admin/roles/{probe_role}/permissions").as_str())
            .set_json(serde_json::json!({
                "permissions": [{ "code": "documents:read", "effect": 0 }]
            })),
        &token,
    )
    .to_request();
    assert_eq!(
        test::call_service(&app, req).await.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "a code outside the catalog is refused"
    );

    let unknown = Uuid::new_v4();
    let req = authorized(
        test::TestRequest::put()
            .uri(format!("/admin/roles/{unknown}/permissions").as_str())
            .set_json(serde_json::json!({
                "permissions": [{ "code": "users:read", "effect": 0 }]
            })),
        &token,
    )
    .to_request();
    assert_eq!(
        test::call_service(&app, req).await.status(),
        StatusCode::NOT_FOUND,
        "an unknown role id is a 404"
    );
}

#[actix_web::test]
async fn update_refuses_a_scope_naming_a_resource_outside_the_catalog() {
    seed_catalog();
    let db = TestDb::new().await;
    let subject = subject_with_roles(&db, &["admin"]).await;
    let app = admin_app!(&db);
    let config = test_config();
    let token = bearer(&config, subject);
    let scratch = scratch_role(&db).await;

    // The instance check compares the target id and never the scope type, so a
    // scope naming an unknown resource would let the role grant its codes over
    // a record of another resource that happens to share the id.
    let req = authorized(
        test::TestRequest::patch()
            .uri(format!("/admin/roles/{scratch}").as_str())
            .set_json(serde_json::json!({
                "name": format!("scoped-{}", &Uuid::new_v4().to_string()[..8]),
                "resource_type": "company",
                "resource_id": Uuid::new_v4().to_string()
            })),
        &token,
    )
    .to_request();
    assert_eq!(
        test::call_service(&app, req).await.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "a scope names a resource of the catalog"
    );

    // A resource of the catalog travels freely.
    let req = authorized(
        test::TestRequest::patch()
            .uri(format!("/admin/roles/{scratch}").as_str())
            .set_json(serde_json::json!({
                "name": format!("scoped-{}", &Uuid::new_v4().to_string()[..8]),
                "resource_type": "users",
                "resource_id": Uuid::new_v4().to_string()
            })),
        &token,
    )
    .to_request();
    assert_eq!(
        test::call_service(&app, req).await.status(),
        StatusCode::OK,
        "a known resource scopes the role"
    );
}

#[actix_web::test]
async fn put_refuses_a_code_the_catalog_no_longer_holds() {
    seed_catalog();
    let db = TestDb::new().await;
    // The wildcard authority expands to every code of the model, so the actor
    // holds a code the catalog lost: the escalation guard cannot catch this
    // one, and the resolution would silently drop the code after the delete.
    let _wildcard = create_permission(&db, "all:manage", "All manage").await;
    let actor_role =
        probe_role_with_links(&db, &["all:manage", "roles:read", "roles:update"]).await;
    let _cleanup = ScratchRoles::new(vec![actor_role]);
    let actor = subject_with_role_id(&db, actor_role).await;
    let target = scratch_role(&db).await;
    let app = admin_app!(&db);
    let config = test_config();
    let token = bearer(&config, actor);

    let deleted = delete_permission(&db, "upload:read").await;
    assert!(!deleted.is_nil());

    let req = authorized(
        test::TestRequest::put()
            .uri(format!("/admin/roles/{target}/permissions").as_str())
            .set_json(serde_json::json!({
                "permissions": [{ "code": "upload:read", "effect": 0 }]
            })),
        &token,
    )
    .to_request();
    assert_eq!(
        test::call_service(&app, req).await.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "a code the catalog does not hold is refused before the delete"
    );

    let req = authorized(
        test::TestRequest::get().uri(format!("/admin/roles/{target}/permissions").as_str()),
        &token,
    )
    .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        codes(&body_json(resp).await).is_empty(),
        "a refused write leaves the role with no link and no phantom one"
    );
}

/// Creates a catalog row for a code and answers its id.
async fn create_permission(db: &TestDb, code: &str, name: &str) -> Uuid {
    let mut conn = db.pool().get().await.expect("Failed to get connection");

    #[derive(diesel::QueryableByName)]
    struct IdRow {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        id: Uuid,
    }

    diesel::sql_query(
        "INSERT INTO permissions (id, code, name, description, created_at, updated_at) \
         VALUES (gen_random_uuid(), $1, $2, NULL, NOW(), NOW()) \
         ON CONFLICT (code) DO UPDATE SET name = EXCLUDED.name \
         RETURNING id",
    )
    .bind::<diesel::sql_types::Text, _>(code)
    .bind::<diesel::sql_types::Text, _>(name)
    .get_result::<IdRow>(&mut *conn)
    .await
    .expect("permission insert failed")
    .id
}

/// Deletes a canonical permission row and answers its id: the catalog is
/// editable at runtime, so a code may parse and still hold no row. The
/// additive seed re-inserts it with its canonical name on the next run.
async fn delete_permission(db: &TestDb, code: &str) -> Uuid {
    let mut conn = db.pool().get().await.expect("Failed to get connection");

    #[derive(diesel::QueryableByName)]
    struct IdRow {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        id: Uuid,
    }

    let id = diesel::sql_query("SELECT id FROM permissions WHERE code = $1")
        .bind::<diesel::sql_types::Text, _>(code)
        .get_result::<IdRow>(&mut *conn)
        .await
        .unwrap_or_else(|error| panic!("permission lookup failed for {code}: {error}"))
        .id;

    diesel::sql_query("DELETE FROM permissions WHERE id = $1")
        .bind::<diesel::sql_types::Uuid, _>(id)
        .execute(&mut *conn)
        .await
        .expect("the permission removal failed");

    id
}

#[actix_web::test]
async fn delete_refuses_the_admin_and_the_default_role_and_accepts_a_scratch_one() {
    seed_catalog();
    let db = TestDb::new().await;
    let subject = subject_with_roles(&db, &["admin"]).await;
    let app = admin_app!(&db);
    let config = test_config();
    let token = bearer(&config, subject);

    let admin_role = role_id(&db, "admin").await;
    let req = authorized(
        test::TestRequest::delete().uri(format!("/admin/roles/{admin_role}").as_str()),
        &token,
    )
    .to_request();
    assert_eq!(
        test::call_service(&app, req).await.status(),
        StatusCode::FORBIDDEN,
        "the administrator role is not deletable"
    );

    let default_role = role_id(&db, "customer").await;
    let req = authorized(
        test::TestRequest::delete().uri(format!("/admin/roles/{default_role}").as_str()),
        &token,
    )
    .to_request();
    assert_eq!(
        test::call_service(&app, req).await.status(),
        StatusCode::FORBIDDEN,
        "the registration default role is not deletable"
    );

    let scratch = scratch_role(&db).await;
    let req = authorized(
        test::TestRequest::delete().uri(format!("/admin/roles/{scratch}").as_str()),
        &token,
    )
    .to_request();
    assert_eq!(
        test::call_service(&app, req).await.status(),
        StatusCode::OK,
        "a role that grants nothing and holds no member is deletable"
    );
}

#[actix_web::test]
async fn get_members_lists_the_decrypted_emails() {
    seed_catalog();
    let db = TestDb::new().await;
    let member = subject_with_roles(&db, &["admin"]).await;
    let app = admin_app!(&db);
    let config = test_config();
    let admin_role = role_id(&db, "admin").await;

    let req = authorized(
        test::TestRequest::get().uri(format!("/admin/roles/{admin_role}/members").as_str()),
        &bearer(&config, member),
    )
    .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let members = body_json(resp).await;
    let entries = members.as_array().expect("the members array");
    let listed = entries
        .iter()
        .find(|entry| entry["id"] == member.to_string())
        .expect("the member of the admin role");
    let email = listed["email"].as_str().expect("a decrypted email");
    assert!(email.ends_with("@example.com"), "the email is decrypted");
    assert!(
        listed["display_name"].is_null(),
        "the subject has no profile, so the display name is null"
    );
}

#[actix_web::test]
async fn update_refuses_to_scope_the_administrator_role() {
    seed_catalog();
    let db = TestDb::new().await;
    let subject = subject_with_roles(&db, &["admin"]).await;
    let app = admin_app!(&db);
    let config = test_config();
    let token = bearer(&config, subject);
    let admin_role = role_id(&db, "admin").await;

    // A scoped rule grants nothing at the class level, so scoping the
    // administrator role would empty the class level administrator sources
    // and no request to the roles endpoints would ever be authorized again.
    let req = authorized(
        test::TestRequest::patch()
            .uri(format!("/admin/roles/{admin_role}").as_str())
            .set_json(serde_json::json!({
                "name": "admin",
                "resource_type": "users",
                "resource_id": Uuid::new_v4().to_string()
            })),
        &token,
    )
    .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "the administrator role keeps its class level scope"
    );

    let req = authorized(
        test::TestRequest::get().uri("/admin/roles?per_page=100"),
        &token,
    )
    .to_request();
    let resp = test::call_service(&app, req).await;
    let listed = body_json(resp).await;
    let entry = listed["data"]
        .as_array()
        .expect("the roles array")
        .iter()
        .find(|role| role["id"] == admin_role.to_string())
        .expect("the admin role in the list");
    assert!(
        entry["resource_type"].is_null(),
        "the refused write leaves the administrator role class level"
    );
}

#[actix_web::test]
async fn update_refuses_to_rename_the_protected_role_names() {
    seed_catalog();
    let db = TestDb::new().await;
    let subject = subject_with_roles(&db, &["admin"]).await;
    let app = admin_app!(&db);
    let config = test_config();
    let token = bearer(&config, subject);

    // The rules of the catalog name these roles, so a rename would break the
    // ability builder that maps a role name to its codes.
    for protected in ["admin", "customer"] {
        let protected_role = role_id(&db, protected).await;
        let req = authorized(
            test::TestRequest::patch()
                .uri(format!("/admin/roles/{protected_role}").as_str())
                .set_json(serde_json::json!({
                    "name": format!("renamed-{protected}"),
                    "resource_type": null,
                    "resource_id": null
                })),
            &token,
        )
        .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "the {protected} role name is protected"
        );
    }

    // A role the test created carries no contract, so it renames freely. The
    // name stays under the fifty characters the validator allows.
    let scratch = scratch_role(&db).await;
    let tag = &Uuid::new_v4().to_string()[..8];
    let req = authorized(
        test::TestRequest::patch()
            .uri(format!("/admin/roles/{scratch}").as_str())
            .set_json(serde_json::json!({
                "name": format!("renamed-{tag}"),
                "resource_type": null,
                "resource_id": null
            })),
        &token,
    )
    .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), StatusCode::OK);
}

#[actix_web::test]
async fn update_refuses_a_name_another_role_already_holds() {
    seed_catalog();
    let db = TestDb::new().await;
    let subject = subject_with_roles(&db, &["admin"]).await;
    let app = admin_app!(&db);
    let config = test_config();
    let token = bearer(&config, subject);

    // The name is the contract the ability builder reads, so two roles may
    // never share one: the repository would then answer two ids for one name.
    let scratch = scratch_role(&db).await;
    let req = authorized(
        test::TestRequest::patch()
            .uri(format!("/admin/roles/{scratch}").as_str())
            .set_json(serde_json::json!({
                "name": "editor",
                "resource_type": null,
                "resource_id": null
            })),
        &token,
    )
    .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        StatusCode::CONFLICT,
        "a role name is unique across the catalog"
    );
}

#[actix_web::test]
async fn put_refuses_to_grant_an_authority_the_actor_does_not_hold() {
    seed_catalog();
    let db = TestDb::new().await;
    // The actor may edit the links of a role, and holds nothing beyond the
    // two administrator codes: the role read and the role update.
    let actor_role = probe_role_with_links(&db, &["roles:read", "roles:update"]).await;
    let actor = subject_with_role_id(&db, actor_role).await;
    // The target is a plain role with no links at all.
    let target = scratch_role(&db).await;
    let app = admin_app!(&db);
    let config = test_config();
    let token = bearer(&config, actor);

    // Granting the user delete would hand every holder of the target an
    // authority the actor does not hold: the write is an escalation.
    let req = authorized(
        test::TestRequest::put()
            .uri(format!("/admin/roles/{target}/permissions").as_str())
            .set_json(serde_json::json!({
                "permissions": [{ "code": "users:delete", "effect": 0 }]
            })),
        &token,
    )
    .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "the actor may not grant an authority it does not hold"
    );

    // The codes the actor holds travel freely.
    let req = authorized(
        test::TestRequest::put()
            .uri(format!("/admin/roles/{target}/permissions").as_str())
            .set_json(serde_json::json!({
                "permissions": [{ "code": "roles:read", "effect": 0 }]
            })),
        &token,
    )
    .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "an authority the actor holds may be granted"
    );

    // The actor role is a second class level holder of the administrator
    // codes: the guard removes the two roles the test created when the scope
    // ends, so a panicking assertion cannot leave the source behind and answer
    // the lockout guard of the sibling tests.
    let _cleanup = ScratchRoles::new(vec![actor_role, target]);
}

/// Removes the roles a test created, with their links and assignments: the
/// suites share one database, so a leftover role answers the guards of the
/// tests that run after this one.
fn remove_scratch_roles(database_url: &str, role_ids: &[Uuid]) {
    use backend::db::schema::{roles as roles_table, roles_permissions, users_roles};
    use diesel::{Connection, ExpressionMethods, QueryDsl};

    let mut conn = diesel::PgConnection::establish(database_url)
        .expect("Failed to connect for the scratch cleanup");
    let ids = role_ids.to_vec();

    // The file also pulls the async trait of the same name into scope, so the
    // calls name their trait explicitly instead of relying on the method
    // resolution.
    diesel::RunQueryDsl::execute(
        diesel::delete(users_roles::table.filter(users_roles::role_id.eq_any(&ids))),
        &mut conn,
    )
    .expect("user role cleanup failed");

    diesel::RunQueryDsl::execute(
        diesel::delete(roles_permissions::table.filter(roles_permissions::role_id.eq_any(&ids))),
        &mut conn,
    )
    .expect("role permission cleanup failed");

    diesel::RunQueryDsl::execute(
        diesel::delete(roles_table::table.filter(roles_table::id.eq_any(&ids))),
        &mut conn,
    )
    .expect("role cleanup failed");
}

/// The scratch roles of a test, removed when the test scope ends.
///
/// The removal rides on [`Drop`] so a panicking assertion cleans up too: the
/// suites share one database, and a leftover class level holder of the
/// administrator codes would answer the lockout guard of the tests that run
/// after this one.
struct ScratchRoles {
    database_url: String,
    ids: Vec<Uuid>,
}

impl ScratchRoles {
    fn new(ids: Vec<Uuid>) -> Self {
        Self {
            database_url: database_url(),
            ids,
        }
    }
}

impl Drop for ScratchRoles {
    fn drop(&mut self) {
        remove_scratch_roles(&self.database_url, &self.ids);
    }
}

/// Creates a role with the given scope and allow links, returning its id
/// and name.
async fn create_role_with_codes(
    db: &TestDb,
    resource_type: Option<&str>,
    resource_id: Option<Uuid>,
    codes: &[&str],
) -> (Uuid, String) {
    use backend::db::schema::{permissions, roles, roles_permissions};

    let mut conn = db.pool().get().await.expect("Failed to get connection");
    let name = format!("probe-{}", Uuid::new_v4());
    let role_id: Uuid = diesel::insert_into(roles::table)
        .values(backend::models::role::NewRole {
            name: name.clone(),
            resource_type: resource_type.map(str::to_string),
            resource_id,
        })
        .returning(roles::id)
        .get_result(&mut *conn)
        .await
        .expect("role insert failed");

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

    (role_id, name)
}

#[actix_web::test]
async fn unscoping_a_role_beyond_the_actors_authority_is_refused() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = test_config();

    // The actor may administer roles, but holds neither the code the
    // scoped role carries.
    let (lite_role_id, _) =
        create_role_with_codes(&db, None, None, &["roles:read", "roles:update"]).await;
    let actor = subject_with_role_ids(&db, &[lite_role_id]).await;

    let target = subject_with_role_ids(&db, &[]).await;
    let (scoped_id, scoped_name) =
        create_role_with_codes(&db, Some("users"), Some(target), &["users:delete"]).await;

    let app = admin_app!(&db);

    let req = test::TestRequest::patch()
        .uri(format!("/admin/roles/{scoped_id}").as_str())
        .insert_header((
            actix_web::http::header::AUTHORIZATION,
            format!("Bearer {}", bearer(&config, actor)),
        ))
        .set_json(serde_json::json!({
            "name": scoped_name,
            "resource_type": null,
            "resource_id": null
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "unscoping a role must not grant class-level codes the actor lacks"
    );

    // An administrator unscopes the same role without trouble.
    let admin = subject_with_roles(&db, &["admin"]).await;
    let req = test::TestRequest::patch()
        .uri(format!("/admin/roles/{scoped_id}").as_str())
        .insert_header((
            actix_web::http::header::AUTHORIZATION,
            format!("Bearer {}", bearer(&config, admin)),
        ))
        .set_json(serde_json::json!({
            "name": scoped_name,
            "resource_type": null,
            "resource_id": null
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK, "the administrator unscopes");

    // The lite role holds both administrator codes at class level: remove
    // the probe roles so later suites read the same guard state.
    let mut conn = db.pool().get().await.expect("Failed to get connection");
    diesel::delete(backend::db::schema::roles::table.find(lite_role_id))
        .execute(&mut *conn)
        .await
        .expect("lite role cleanup failed");
    diesel::delete(backend::db::schema::roles::table.find(scoped_id))
        .execute(&mut *conn)
        .await
        .expect("scoped role cleanup failed");
}

#[actix_web::test]
async fn create_role_refuses_a_protected_name_and_a_taken_name() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = test_config();
    let subject = subject_with_roles(&db, &["admin"]).await;
    let app = admin_app!(&db);
    let token = bearer(&config, subject);

    // A protected canonical name cannot be created afresh.
    let req = authorized(
        test::TestRequest::post()
            .uri("/admin/roles")
            .set_json(serde_json::json!({
                "name": "admin",
                "resource_type": null,
                "resource_id": null
            })),
        &token,
    )
    .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "creating a role with a protected name is refused"
    );

    // A free name succeeds once; the repeat is a conflict, not a 500
    // from the unique index.
    let unique_name = format!("probe-create-{}", Uuid::new_v4());
    for (attempt, expected) in [(1, StatusCode::CREATED), (2, StatusCode::CONFLICT)] {
        let req = authorized(
            test::TestRequest::post()
                .uri("/admin/roles")
                .set_json(serde_json::json!({
                    "name": unique_name,
                    "resource_type": null,
                    "resource_id": null
                })),
            &token,
        )
        .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            expected,
            "create attempt {attempt} answers {expected}"
        );
    }
}

#[actix_web::test]
async fn role_members_require_the_users_read_authority() {
    seed_catalog();
    let db = TestDb::new().await;
    let config = test_config();

    let (lite_role_id, _) = create_role_with_codes(&db, None, None, &["roles:read"]).await;
    let lite_subject = subject_with_role_ids(&db, &[lite_role_id]).await;
    let admin_role_id = role_id(&db, "admin").await;

    let app = admin_app!(&db);

    // roles:read alone must not unlock the members' decrypted emails.
    let req = authorized(
        test::TestRequest::get().uri(format!("/admin/roles/{admin_role_id}/members").as_str()),
        &bearer(&config, lite_subject),
    )
    .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "listing members requires users:read on top of roles:read"
    );
}
