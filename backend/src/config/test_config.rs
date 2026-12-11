//! Shared helpers to build a valid `AppConfig` for tests.
//!
//! Used by unit tests across the crate (security, repositories, controllers,
//! services, middleware). Values are deterministic (seeded RNG) so tests are
//! reproducible while still using realistic key formats.

use base64::Engine;
use rand::{Rng, RngCore, SeedableRng};
use time::OffsetDateTime;

use crate::config::app_config::{AppConfig, EmailTransportKind, Environment, JwtSecretKey};

/// Generate a deterministic base64-encoded key using a seeded RNG.
fn generate_deterministic_base64_key(byte_length: usize, seed: u64) -> String {
    let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
    let mut bytes = vec![0u8; byte_length];
    rng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::STANDARD.encode(&bytes)
}

/// Generate a deterministic string using a seeded RNG.
fn generate_deterministic_string(length: usize, seed: u64) -> String {
    let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
    let charset: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    (0..length)
        .map(|_| {
            let idx = rng.gen_range(0..charset.len());
            charset[idx] as char
        })
        .collect()
}

/// Read a test endpoint from the environment the way every integration suite
/// does, with the historical local default as the last resort. The URL used
/// to be hardcoded with credentials in it: a suite that pointed at another
/// database silently kept writing to the compiled-in one.
fn endpoint_from_env(variable: &str, default: &str) -> String {
    std::env::var(variable).unwrap_or_else(|_| default.to_string())
}

/// Build a deterministic, realistic `AppConfig` for tests.
pub fn test_config() -> AppConfig {
    AppConfig {
        host: "127.0.0.1".to_string(),
        port: 8080,
        https_port: 8443,
        tls_enabled: false,
        tls_cert_path: "cert.pem".to_string(),
        tls_key_path: "key.pem".to_string(),
        frontend_url: "http://localhost:3000".to_string(),
        environment: Environment::Test,
        database_url: endpoint_from_env(
            "DATABASE_URL_TEST",
            "postgres://boilerplate:password@localhost:5432/boilerplate_test",
        ),
        db_pool_size: 1,
        db_pool_min_idle: Some(1),
        db_pool_max_lifetime_secs: Some(1800),
        db_pool_idle_timeout_secs: Some(600),
        db_pool_connection_timeout_secs: 10,
        db_statement_timeout_secs: 30,
        redis_url: endpoint_from_env("REDIS_URL_TEST", "redis://127.0.0.1:6379").to_string(),
        redis_pool_size: 10,
        jwt_secret: generate_deterministic_string(32, 0x9E3779B97F4A7C15),
        jwt_public_key: None,
        jwt_audience: crate::middleware::auth::DEFAULT_TOKEN_AUDIENCE.to_string(),
        jwt_access_expiry_secs: 3600,
        jwt_refresh_expiry_secs: 3600,
        master_key: generate_deterministic_base64_key(32, 0xC0FFEE),
        blind_index_key: generate_deterministic_base64_key(32, 0xDEADBEEF),
        current_encryption_key_version: 1,
        backend_api_keys: vec![],
        resend_api_key: String::new(),
        email_from: String::new(),
        email_from_name: String::new(),
        email_transport: EmailTransportKind::Resend,
        smtp_url: String::new(),
        smtp_timeout_secs: 30,
        bunny_storage_zone: String::new(),
        bunny_storage_key: String::new(),
        bunny_cdn_url: String::new(),
        bunny_token_key: String::new(),
        bunny_stream_library_id: String::new(),
        bunny_stream_key: String::new(),
        bunny_stream_webhook_secret: String::new(),
        b2_key_id: String::new(),
        b2_application_key: String::new(),
        b2_bucket_id: String::new(),
        b2_bucket_name: String::new(),
        b2_endpoint: String::new(),
        stripe_secret_key: String::new(),
        stripe_webhook_secret: String::new(),
        stripe_publishable_key: String::new(),
        pix_webhook_secret: String::new(),
        platform_commission_percent: 20.0,
        min_subscription_price_cents: 500,
        max_subscription_price_cents: 50_000,
        min_withdrawal_amount_cents: 2_000,
        totp_issuer: "Test".to_string(),
        totp_encryption_key: generate_deterministic_base64_key(32, 0x07E57C0DE),
        totp_encryption_key_version: 1,
        totp_encryption_previous_keys: String::new(),
        max_video_size_bytes: 1000,
        max_photo_size_bytes: 1000,
        max_audio_size_bytes: 1000,
        json_payload_limit: 1024 * 1024,
        form_payload_limit: 2 * 1024 * 1024,
        csrf_secret_key: generate_deterministic_string(32, 0xCAFEBABE),
        refresh_token_hash_salt: generate_deterministic_string(16, 0xFEEDFACE),
        account_lockout_duration_secs: 15 * 60,
        rate_limit_enabled: true,
        register_daily_limit: 2000,
        register_default_role: "customer".to_string(),
        alert_429_enabled: true,
        alert_429_threshold_share: 0.10,
        alert_429_window_secs: 30,
        captcha_provider: crate::security::captcha::CaptchaProvider::None,
        captcha_secret: None,
        captcha_verify_url: None,
        disposable_email_blocking: false,
        extra_disposable_domains: vec![],
        email_mx_check_enabled: false,
        email_dns_resolver_url: None,
        cookie_secure_override: false,
        argon2_m_cost: 65536,
        argon2_t_cost: 3,
        argon2_p_cost: 1,
        trusted_proxies: vec![],
        jwt_secrets: vec![JwtSecretKey {
            kid: "test-key-1".to_string(),
            secret: generate_deterministic_string(32, 0x9E3779B97F4A7C15),
            created_at: OffsetDateTime::from_unix_timestamp(0).unwrap(),
            expires_at: None,
        }],
    }
}
