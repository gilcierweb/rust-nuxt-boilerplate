use std::io::Write;

use actix_multipart::Multipart;
use actix_web::{HttpResponse, post, web};
use futures_util::StreamExt;
use serde::Serialize;
use tempfile::NamedTempFile;
use utoipa::ToSchema;

use crate::authz::ability::{AbilityAction, AbilityResource, CurrentAbility};
use crate::config::AppConfig;
use crate::errors::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::repositories::AppContainer;
use crate::utils::file_validation::{
    FileCategory, FileLimits, FileValidationError, ValidatedFile, detect_category,
    max_size_for_category, validate_upload,
};

/// Maximum bytes to buffer for magic byte detection before streaming the rest.
const MAGIC_BYTES_PREFIX: usize = 8192;

/// Response returned after a successful upload validation.
#[derive(Debug, Serialize, ToSchema)]
pub struct UploadResponse {
    pub filename: String,
    pub content_type: String,
    pub category: &'static str,
    pub size_bytes: u64,
}

impl From<ValidatedFile> for UploadResponse {
    fn from(v: ValidatedFile) -> Self {
        Self {
            filename: v.safe_filename,
            content_type: v.content_type,
            category: match v.category {
                FileCategory::Photo => "photo",
                FileCategory::Video => "video",
                FileCategory::Audio => "audio",
                FileCategory::Document => "document",
            },
            size_bytes: v.size_bytes,
        }
    }
}

/// The byte cap enforced while streaming: the declared category limit,
/// or the largest configured limit for an undeclared category. The temp
/// file must stop growing the moment the cap is crossed, not after the
/// whole body landed on disk.
fn streaming_size_cap(declared_mime: &str, limits: &FileLimits) -> u64 {
    match detect_category(declared_mime) {
        Some(category) => max_size_for_category(category, limits),
        None => [
            limits.max_photo_size_bytes,
            limits.max_video_size_bytes,
            limits.max_audio_size_bytes,
            limits.max_document_size_bytes,
        ]
        .into_iter()
        .max()
        .unwrap_or(0),
    }
}

fn limits_from_config(config: &AppConfig) -> FileLimits {
    FileLimits {
        max_photo_size_bytes: config.max_photo_size_bytes,
        max_video_size_bytes: config.max_video_size_bytes,
        max_audio_size_bytes: config.max_audio_size_bytes,
        max_document_size_bytes: 20 * 1024 * 1024,
    }
}

fn file_validation_error_to_app(err: FileValidationError) -> AppError {
    match err {
        FileValidationError::FileTooLarge { .. } => AppError::BadRequest(err.to_string()),
        FileValidationError::UnsupportedMimeType(_) => AppError::BadRequest(err.to_string()),
        FileValidationError::MimeTypeMismatch { .. } => AppError::BadRequest(err.to_string()),
        FileValidationError::ExtensionMismatch { .. } => AppError::BadRequest(err.to_string()),
        FileValidationError::EmptyFile => AppError::BadRequest(err.to_string()),
        FileValidationError::PathTraversalAttempt => AppError::BadRequest(err.to_string()),
        FileValidationError::NoFileExtension => AppError::BadRequest(err.to_string()),
        FileValidationError::UnsafeFilename => AppError::BadRequest(err.to_string()),
    }
}

/// Upload a single file via multipart form-data.
///
/// The `file` field must contain the file content. The `content_type` field
/// is optional and overrides the declared MIME type from the multipart header.
///
/// # Security
///
/// - Magic bytes are verified against the declared MIME type
/// - Filenames are sanitized: path traversal, null bytes, and dangerous
///   extensions (`.php`, `.exe`, etc.) are rejected
/// - File size is enforced per category
/// - Original filenames are never used for storage
#[utoipa::path(
    post,
    path = "/api/v1/admin/upload",
    tag = "upload",
    request_body(
        content_type = "multipart/form-data",
        description = "Multipart payload with a single `file` field"
    ),
    responses(
        (status = 200, description = "File validated", body = UploadResponse),
        (status = 400, description = "File rejected (size, MIME type, or filename)"),
        (status = 401, description = "Authentication required")
    ),
    security(("bearer_auth" = []))
)]
#[post("/upload")]
pub async fn upload_file(
    _user: AuthUser,
    ability: CurrentAbility,
    mut payload: Multipart,
    container: web::Data<AppContainer>,
) -> AppResult<HttpResponse> {
    ability.authorize(AbilityAction::Create, AbilityResource::Upload)?;

    let limits = limits_from_config(container.config.as_ref());

    while let Some(item) = payload.next().await {
        let mut field = item.map_err(|e| AppError::BadRequest(e.to_string()))?;
        let content_disposition = field.content_disposition();
        let field_name = content_disposition
            .as_ref()
            .and_then(|cd| cd.get_name())
            .unwrap_or("")
            .to_string();

        if field_name != "file" {
            continue;
        }

        let original_filename = content_disposition
            .as_ref()
            .and_then(|cd| cd.get_filename())
            .unwrap_or("unknown")
            .to_string();

        let declared_mime = field
            .content_type()
            .map(|m| m.to_string())
            .unwrap_or_else(|| "application/octet-stream".to_string());

        let streaming_cap = streaming_size_cap(&declared_mime, &limits);

        // Create a temp file to stream the upload to
        let mut temp_file = NamedTempFile::new().map_err(|e| AppError::Internal(e.to_string()))?;
        let mut total_size: u64 = 0;
        let mut prefix_buf = Vec::with_capacity(MAGIC_BYTES_PREFIX);

        // Stream the file to disk while capturing the first bytes for magic byte detection
        while let Some(chunk) = field.next().await {
            let chunk = chunk.map_err(|e| AppError::BadRequest(e.to_string()))?;
            total_size += chunk.len() as u64;

            if total_size > streaming_cap {
                return Err(file_validation_error_to_app(
                    FileValidationError::FileTooLarge {
                        max: streaming_cap,
                        actual: total_size,
                    },
                ));
            }

            // Capture prefix for magic byte detection
            if prefix_buf.len() < MAGIC_BYTES_PREFIX {
                let remaining = MAGIC_BYTES_PREFIX - prefix_buf.len();
                let take = chunk.len().min(remaining);
                prefix_buf.extend_from_slice(&chunk[..take]);
            }

            // Write chunk to temp file
            temp_file
                .write_all(&chunk)
                .map_err(|e| AppError::Internal(e.to_string()))?;
        }

        // Validate the upload using the captured prefix
        let _validated = validate_upload(
            &original_filename,
            &declared_mime,
            total_size,
            &prefix_buf,
            &limits,
        )
        .map_err(file_validation_error_to_app)?;

        // The file passed validation, but this boilerplate does not ship a
        // storage backend: persisting would silently drop the bytes. Be honest
        // about that instead of returning 200 for a file that is never stored.
        return Ok(HttpResponse::NotImplemented().json(serde_json::json!({
            "error": t!("upload.storage_not_configured").into_owned()
        })));
    }

    Err(AppError::BadRequest(
        t!("upload.no_file_field").into_owned(),
    ))
}

/// Register all upload routes (relative paths — mounted under `/admin` scope by `router.rs`).
pub fn config(cfg: &mut web::ServiceConfig) {
    cfg.service(upload_file);
}

#[cfg(test)]
pub fn test_config(cfg: &mut web::ServiceConfig) {
    cfg.service(web::scope("/admin").configure(config));
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use actix_web::HttpMessage;
    use actix_web::http::StatusCode;
    use actix_web::{App, web};
    use time::OffsetDateTime;

    use super::*;
    use crate::authz::test_helpers::ability_from_codes;
    use crate::middleware::auth::Claims;

    fn test_claims() -> Claims {
        Claims {
            sub: uuid::Uuid::new_v4(),
            profile_id: uuid::Uuid::new_v4(),
            role: 0,
            token_use: "access".to_string(),
            exp: 0,
            iat: 0,
            nbf: 0,
            aud: crate::middleware::auth::DEFAULT_TOKEN_AUDIENCE.to_string(),
            jti: None,
            credential_version: None,
        }
    }

    #[actix_web::test]
    async fn upload_resolves_limits_from_the_container() {
        // Regression: the handler used to extract `Data<AppConfig>`, which is
        // never registered in production (only `Data<AppState>` and
        // `Data<AppContainer>` are), so every upload answered 500.
        let mut container = crate::repositories::mocks::mock_container();
        let mut config = (*container.config).clone();
        config.max_photo_size_bytes = 1024;
        container.config = Arc::new(config);

        let app = actix_web::test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .configure(crate::controllers::upload_controller::test_config),
        )
        .await;

        // No `file` field in the multipart body: the handler must reach the
        // "no file field" branch (400), not fail extracting its dependencies.
        let req = actix_web::test::TestRequest::post()
            .uri("/admin/upload")
            .to_request();
        req.extensions_mut().insert(test_claims());
        req.extensions_mut()
            .insert(ability_from_codes(uuid::Uuid::new_v4(), &["upload:create"]));

        let response = actix_web::test::call_service(&app, req).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    fn test_app_config() -> AppConfig {
        use crate::config::app_config::Environment;

        AppConfig {
            host: "127.0.0.1".to_string(),
            port: 8080,
            https_port: 8443,
            tls_enabled: false,
            tls_cert_path: String::new(),
            tls_key_path: String::new(),
            frontend_url: "http://localhost:3000".to_string(),
            environment: Environment::Test,
            database_url: "postgres://localhost/test".to_string(),
            db_pool_size: 1,
            db_pool_min_idle: Some(1),
            db_pool_max_lifetime_secs: Some(1800),
            db_pool_idle_timeout_secs: Some(600),
            db_pool_connection_timeout_secs: 10,
            db_statement_timeout_secs: 30,
            redis_url: "redis://127.0.0.1:6379".to_string(),
            redis_pool_size: 10,
            jwt_secret: "test-secret-key-for-unit-tests-32b!".to_string(),
            jwt_public_key: None,
            jwt_audience: crate::middleware::auth::DEFAULT_TOKEN_AUDIENCE.to_string(),
            jwt_access_expiry_secs: 3600,
            jwt_refresh_expiry_secs: 3600,
            master_key: "dGVzdC1tYXN0ZXIta2V5LWZvci11bml0LXRlc3RzLTMyYiE=".to_string(),
            blind_index_key: "dGVzdC1ibGluZC1pbmRleC1rZXktZm9yLXVuaXQtdGVzdHM=".to_string(),
            current_encryption_key_version: 1,
            backend_api_keys: vec![],
            resend_api_key: String::new(),
            email_from: String::new(),
            email_from_name: String::new(),
            email_transport: crate::config::app_config::EmailTransportKind::Resend,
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
            platform_commission_percent: 20.0,
            min_subscription_price_cents: 500,
            max_subscription_price_cents: 50_000,
            min_withdrawal_amount_cents: 2_000,
            totp_issuer: "Test".to_string(),
            totp_encryption_key: String::new(),
            totp_encryption_key_version: 1,
            totp_encryption_previous_keys: String::new(),
            max_video_size_bytes: 50 * 1024 * 1024,
            max_photo_size_bytes: 5 * 1024 * 1024,
            max_audio_size_bytes: 10 * 1024 * 1024,
            json_payload_limit: 16 * 1024 * 1024,
            form_payload_limit: 20 * 1024 * 1024,
            csrf_secret_key: "test-csrf-key-32-chars-long!!!!!".to_string(),
            refresh_token_hash_salt: "test-salt-for-refresh-tokens-16b!".to_string(),
            account_lockout_duration_secs: 15 * 60,
            pix_webhook_secret: String::new(),
            rate_limit_enabled: false,
            captcha_provider: crate::security::captcha::CaptchaProvider::None,
            captcha_secret: None,
            captcha_verify_url: None,
            disposable_email_blocking: false,
            extra_disposable_domains: vec![],
            email_mx_check_enabled: false,
            email_dns_resolver_url: None,
            register_daily_limit: 2000,
            register_default_role: "customer".to_string(),
            alert_429_enabled: true,
            alert_429_threshold_share: 0.10,
            alert_429_window_secs: 30,
            cookie_secure_override: false,
            argon2_m_cost: 65536,
            argon2_t_cost: 3,
            argon2_p_cost: 1,
            trusted_proxies: vec![],
            jwt_secrets: vec![crate::config::app_config::JwtSecretKey {
                kid: "test-key-1".to_string(),
                secret: "test-secret-key-for-unit-tests-32b!".to_string(),
                created_at: OffsetDateTime::UNIX_EPOCH,
                expires_at: None,
            }],
        }
    }

    #[test]
    fn streaming_cap_follows_the_declared_category() {
        let limits = FileLimits {
            max_photo_size_bytes: 1024,
            max_video_size_bytes: 2048,
            max_audio_size_bytes: 4096,
            max_document_size_bytes: 512,
        };

        assert_eq!(streaming_size_cap("image/jpeg", &limits), 1024);
        assert_eq!(streaming_size_cap("video/mp4", &limits), 2048);
        // Unknown declared types stream against the largest configured
        // limit instead of an unbounded temp file.
        assert_eq!(
            streaming_size_cap("application/octet-stream", &limits),
            4096
        );
    }

    #[test]
    fn limits_from_config_uses_config_values() {
        let mut config = test_app_config();
        config.max_photo_size_bytes = 1024;
        config.max_video_size_bytes = 2048;
        config.max_audio_size_bytes = 4096;
        let limits = limits_from_config(&config);
        assert_eq!(limits.max_photo_size_bytes, 1024);
        assert_eq!(limits.max_video_size_bytes, 2048);
        assert_eq!(limits.max_audio_size_bytes, 4096);
        assert_eq!(limits.max_document_size_bytes, 20 * 1024 * 1024);
    }

    #[test]
    fn upload_response_category_photo() {
        let v = ValidatedFile {
            safe_filename: "test.jpg".into(),
            content_type: "image/jpeg".into(),
            category: FileCategory::Photo,
            size_bytes: 1024,
        };
        let resp: UploadResponse = v.into();
        assert_eq!(resp.category, "photo");
        assert_eq!(resp.filename, "test.jpg");
    }

    #[test]
    fn upload_response_category_video() {
        let v = ValidatedFile {
            safe_filename: "test.mp4".into(),
            content_type: "video/mp4".into(),
            category: FileCategory::Video,
            size_bytes: 2048,
        };
        let resp: UploadResponse = v.into();
        assert_eq!(resp.category, "video");
    }

    #[test]
    fn upload_response_category_audio() {
        let v = ValidatedFile {
            safe_filename: "test.mp3".into(),
            content_type: "audio/mpeg".into(),
            category: FileCategory::Audio,
            size_bytes: 4096,
        };
        let resp: UploadResponse = v.into();
        assert_eq!(resp.category, "audio");
    }

    #[test]
    fn upload_response_category_document() {
        let v = ValidatedFile {
            safe_filename: "doc.pdf".into(),
            content_type: "application/pdf".into(),
            category: FileCategory::Document,
            size_bytes: 8192,
        };
        let resp: UploadResponse = v.into();
        assert_eq!(resp.category, "document");
    }
}
