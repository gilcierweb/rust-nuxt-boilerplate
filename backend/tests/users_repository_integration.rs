//! Integration tests for the user repository against a real Postgres.
//!
//! Prerequisites:
//! - Postgres at DATABASE_URL_TEST (default:
//!   postgres://postgres:postgres@localhost:5432/test_db) with the migrations applied
//!
//! Every subject is written with a unique address and removed by id, so the
//! suites can run in parallel against the same database.

use backend::config::test_config::test_config;
use backend::db::database::DBPool;
use backend::models::profile::NewProfile;
use backend::models::role::NewRole;
use backend::models::user::NewUser;
use backend::repositories::roles_repository::{IRoleRepository, RolesRepository};
use backend::repositories::traits::users_trait::IUserRepository;
use backend::repositories::users_repository::UsersRepository;
use backend::security::SecurityService;
use backend::services::token_service::hash_token;
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use diesel_async::pooled_connection::AsyncDieselConnectionManager;
use time::OffsetDateTime;
use uuid::Uuid;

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

fn security() -> SecurityService {
    SecurityService::from_config(&test_config()).expect("Failed to build the security service")
}

fn new_user(email: &str, confirmation_token_digest: Option<String>) -> NewUser {
    let protected = security()
        .protect_email(email)
        .expect("Failed to protect the email");
    let now = OffsetDateTime::now_utc();
    let confirmation_sent_at = confirmation_token_digest.as_ref().map(|_digest| now);
    NewUser {
        id: Uuid::new_v4(),
        email_blind_index: protected.blind_index,
        email_encrypted: protected.encrypted,
        encrypted_password: "unusable-test-hash".to_string(),
        confirmation_token_digest,
        confirmation_sent_at,
        unconfirmed_email_blind_index: None,
        unconfirmed_email_encrypted: None,
        encryption_key_version: protected.key_version,
        created_at: now,
        updated_at: now,
    }
}

fn unique_email(prefix: &str) -> String {
    format!("{prefix}-{}@example.com", Uuid::new_v4())
}

async fn create_role(pool: &DBPool) -> Uuid {
    let role = RolesRepository::new(pool.clone())
        .create(&NewRole {
            name: format!("test-role-{}", Uuid::new_v4()),
            resource_type: None,
            resource_id: None,
        })
        .await
        .expect("Failed to create the test role");
    role.id
}

/// Deleting the user cascades into profiles and users_roles.
async fn cleanup_user(pool: &DBPool, user_id: Uuid) {
    use backend::db::schema::users::dsl::*;
    let mut conn = pool.get().await.expect("Failed to get a connection");
    diesel::delete(users.filter(id.eq(user_id)))
        .execute(&mut conn)
        .await
        .expect("Failed to clean the test user");
}

async fn cleanup_role(pool: &DBPool, role_id: Uuid) {
    use backend::db::schema::roles::dsl::*;
    let mut conn = pool.get().await.expect("Failed to get a connection");
    diesel::delete(roles.filter(id.eq(role_id)))
        .execute(&mut conn)
        .await
        .expect("Failed to clean the test role");
}

#[actix_web::test]
async fn confirm_email_keeps_the_stored_address_when_no_pending_email_exists() {
    // Registration confirms the address it already stored: the pending email
    // columns are NULL. The confirmation must not overwrite the stored address
    // with that NULL (the column is NOT NULL).
    let pool = pool();
    let repository = UsersRepository::new(pool.clone());
    let digest = hash_token("confirmation-plaintext", "test-salt");
    let user = new_user(&unique_email("confirm"), Some(digest.clone()));
    let user_id = user.id;
    let stored_blind_index = user.email_blind_index.clone();
    let stored_encrypted = user.email_encrypted.clone();

    repository
        .create(&user)
        .await
        .expect("Failed to create the test user");

    let affected = repository
        .confirm_email(&digest)
        .await
        .expect("confirming a registration must succeed");
    assert_eq!(affected, Some((user_id, false)));

    let confirmed = repository.find(&user_id).await.expect("user exists");
    assert_eq!(confirmed.email_blind_index, stored_blind_index);
    assert_eq!(confirmed.email_encrypted, stored_encrypted);
    assert!(confirmed.confirmed_at.is_some());
    assert!(confirmed.confirmation_token_digest.is_none());

    cleanup_user(&pool, user_id).await;
}

#[actix_web::test]
async fn create_account_writes_the_user_profile_and_role_together() {
    let pool = pool();
    let repository = UsersRepository::new(pool.clone());
    let role_id = create_role(&pool).await;
    let user = new_user(&unique_email("account"), None);
    let user_id = user.id;
    let profile = NewProfile::for_user(user_id, user.encryption_key_version);

    let created = repository
        .create_account(&user, &profile, role_id)
        .await
        .expect("Failed to create the account");
    assert_eq!(created.id, user_id);

    let stored = repository.find(&user_id).await.expect("user exists");
    assert_eq!(stored.id, user_id);

    use backend::db::schema::{profiles, users_roles};
    let mut conn = pool.get().await.expect("Failed to get a connection");
    let profile_count: i64 = profiles::table
        .filter(profiles::user_id.eq(user_id))
        .count()
        .get_result(&mut conn)
        .await
        .expect("Failed to count profiles");
    assert_eq!(profile_count, 1);
    let role_count: i64 = users_roles::table
        .filter(users_roles::user_id.eq(user_id))
        .count()
        .get_result(&mut conn)
        .await
        .expect("Failed to count role links");
    assert_eq!(role_count, 1);

    cleanup_user(&pool, user_id).await;
    cleanup_role(&pool, role_id).await;
}

#[actix_web::test]
async fn create_account_rolls_back_every_table_when_the_email_is_duplicated() {
    let pool = pool();
    let repository = UsersRepository::new(pool.clone());
    let role_id = create_role(&pool).await;
    let email = unique_email("duplicate");

    let first = new_user(&email, None);
    let first_id = first.id;
    repository
        .create_account(&first, &NewProfile::for_user(first_id, 1), role_id)
        .await
        .expect("The first account is created");

    let second = new_user(&email, None);
    let second_id = second.id;
    let duplicate = repository
        .create_account(&second, &NewProfile::for_user(second_id, 1), role_id)
        .await;
    assert!(
        matches!(
            duplicate,
            Err(diesel::result::Error::DatabaseError(
                diesel::result::DatabaseErrorKind::UniqueViolation,
                _
            ))
        ),
        "a duplicated address must surface as a unique violation"
    );

    // The profile insert never commits: no orphan row survives the rollback.
    use backend::db::schema::profiles;
    let mut conn = pool.get().await.expect("Failed to get a connection");
    let orphan_profiles: i64 = profiles::table
        .filter(profiles::user_id.eq(second_id))
        .count()
        .get_result(&mut conn)
        .await
        .expect("Failed to count profiles");
    assert_eq!(orphan_profiles, 0);

    cleanup_user(&pool, first_id).await;
    cleanup_role(&pool, role_id).await;
}

#[actix_web::test]
async fn rehash_password_and_record_login_updates_the_hash_and_the_counters() {
    let pool = pool();
    let repository = UsersRepository::new(pool.clone());
    let role_id = create_role(&pool).await;
    let user = new_user(&unique_email("rehash"), None);
    let user_id = user.id;
    repository
        .create_account(&user, &NewProfile::for_user(user_id, 1), role_id)
        .await
        .expect("Failed to create the account");

    let ip: ipnet::IpNet = "127.0.0.1/32".parse().expect("valid ip");
    repository
        .rehash_password_and_record_login(&user_id, "fresh-argon2-hash", Some(ip))
        .await
        .expect("Failed to rehash and record the login");

    let stored = repository.find(&user_id).await.expect("user exists");
    assert_eq!(stored.encrypted_password, "fresh-argon2-hash");
    assert_eq!(stored.sign_in_count, 1);
    assert!(stored.current_sign_in_at.is_some());
    assert_eq!(stored.current_sign_in_ip, Some(ip));
    assert_eq!(stored.failed_attempts, 0);
    assert!(stored.locked_at.is_none());
    assert!(stored.unlock_token_digest.is_none());

    cleanup_user(&pool, user_id).await;
    cleanup_role(&pool, role_id).await;
}

#[actix_web::test]
async fn consume_backup_code_wins_exactly_once_per_snapshot() {
    let pool = pool();
    let repository = UsersRepository::new(pool.clone());
    let user = new_user(&unique_email("backup-consume"), None);
    let user_id = user.id;
    repository
        .create(&user)
        .await
        .expect("Failed to create the test user");

    let original = vec![Some("hash-a".to_string()), Some("hash-b".to_string())];
    repository
        .update_backup_codes(&user_id, &original)
        .await
        .expect("seed backup codes");

    let mut updated = original.clone();
    updated[0] = None;
    let first = repository
        .consume_backup_code(&user_id, &original, &updated)
        .await
        .expect("first consume");
    assert_eq!(first, 1, "the first consume wins the snapshot race");

    let second = repository
        .consume_backup_code(&user_id, &original, &updated)
        .await
        .expect("second consume");
    assert_eq!(
        second, 0,
        "the same snapshot cannot consume the same code twice"
    );

    cleanup_user(&pool, user_id).await;
}

#[actix_web::test]
async fn consume_reset_token_succeeds_exactly_once() {
    use backend::db::schema::users;

    let pool = pool();
    let repository = UsersRepository::new(pool.clone());
    let digest = hash_token("reset-plaintext", "test-salt");
    let user = new_user(&unique_email("reset-consume"), None);
    let user_id = user.id;
    repository
        .create(&user)
        .await
        .expect("Failed to create the test user");

    {
        let mut conn = pool.get().await.expect("Failed to get connection");
        diesel::update(users::table.find(user_id))
            .set((
                users::reset_password_token_digest.eq(Some(digest.clone())),
                users::reset_password_sent_at.eq(Some(OffsetDateTime::now_utc())),
            ))
            .execute(&mut *conn)
            .await
            .expect("Failed to set the reset token");
    }

    let cutoff = OffsetDateTime::now_utc() - time::Duration::hours(2);
    let first = repository
        .consume_reset_token(&user_id, &digest, "hash-one", cutoff)
        .await
        .expect("first consume");
    assert_eq!(first, 1, "the first consume wins and clears the digest");

    let second = repository
        .consume_reset_token(&user_id, &digest, "hash-two", cutoff)
        .await
        .expect("second consume");
    assert_eq!(second, 0, "the same token cannot be consumed twice");

    let stored = repository.find(&user_id).await.expect("user exists");
    assert_eq!(stored.encrypted_password, "hash-one");
    assert!(stored.reset_password_token_digest.is_none());

    // An expired token (sent before the cutoff) does not consume either.
    let expired_digest = hash_token("reset-expired", "test-salt");
    {
        let mut conn = pool.get().await.expect("Failed to get connection");
        diesel::update(users::table.find(user_id))
            .set((
                users::reset_password_token_digest.eq(Some(expired_digest.clone())),
                users::reset_password_sent_at
                    .eq(Some(OffsetDateTime::now_utc() - time::Duration::hours(3))),
            ))
            .execute(&mut *conn)
            .await
            .expect("Failed to set the expired reset token");
    }
    let expired = repository
        .consume_reset_token(&user_id, &expired_digest, "hash-three", cutoff)
        .await
        .expect("expired consume");
    assert_eq!(expired, 0, "an expired token cannot be consumed");

    cleanup_user(&pool, user_id).await;
}
