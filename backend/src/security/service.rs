#![allow(dead_code)]

use super::blind_index::blind_index;
use super::encryption::{decrypt, decrypt_bound, encrypt_bound};
use super::key_manager::KeyManager;
use super::normalization::{normalize_cpf, normalize_email, normalize_phone};
use crate::config::AppConfig;
use crate::errors::{AppError, AppResult};
use crate::models::user::User;

#[derive(Debug, Clone)]
pub struct ProtectedValue {
    pub blind_index: Vec<u8>,
    pub encrypted: Vec<u8>,
    pub key_version: i32,
}

pub struct SecurityService {
    key_manager: KeyManager,
    current_key_version: u32,
}

/// The context a field value is bound to: purpose and key version. A
/// ciphertext copied into another field (or read under another key
/// version) fails authentication instead of opening as that field.
fn field_aad(purpose: &str, key_version: u32) -> Vec<u8> {
    format!("{purpose}:v2:{key_version}").into_bytes()
}

/// Decrypt a bound field, falling back to the pre-AAD cipher for rows
/// written before the binding existed (the rebind binary upgrades them).
fn decrypt_field(
    encrypted: &[u8],
    key: &[u8],
    key_version: u32,
    purpose: &str,
) -> AppResult<Vec<u8>> {
    match decrypt_bound(encrypted, key, &field_aad(purpose, key_version)) {
        Ok(plaintext) => Ok(plaintext),
        Err(_) => decrypt(encrypted, key),
    }
}

impl SecurityService {
    pub fn from_config(config: &AppConfig) -> AppResult<Self> {
        Ok(Self {
            key_manager: KeyManager::from_base64_keys(&config.master_key, &config.blind_index_key)?,
            current_key_version: config.current_encryption_key_version,
        })
    }

    pub fn from_env() -> AppResult<Self> {
        Ok(Self {
            key_manager: KeyManager::new()?,
            current_key_version: std::env::var("CURRENT_ENCRYPTION_KEY_VERSION")
                .ok()
                .and_then(|value| value.parse::<u32>().ok())
                .unwrap_or(1),
        })
    }

    pub fn normalize_email(&self, email: &str) -> String {
        normalize_email(email)
    }

    pub fn normalize_cpf(&self, cpf: &str) -> String {
        normalize_cpf(cpf)
    }

    pub fn normalize_phone(&self, phone: &str) -> String {
        normalize_phone(phone)
    }

    pub fn protect_email(&self, email: &str) -> AppResult<ProtectedValue> {
        let normalized = self.normalize_email(email);
        self.protect_normalized_value(&normalized, "user-email")
    }

    pub fn protect_cpf(&self, cpf: &str) -> AppResult<ProtectedValue> {
        let normalized = self.normalize_cpf(cpf);
        self.protect_normalized_value(&normalized, "user-cpf")
    }

    pub fn protect_phone(&self, phone: &str) -> AppResult<ProtectedValue> {
        let normalized = self.normalize_phone(phone);
        self.protect_normalized_value(&normalized, "user-phone")
    }

    #[allow(dead_code)]
    pub fn encrypt_optional_field(&self, value: Option<&str>) -> AppResult<Option<Vec<u8>>> {
        match value.map(str::trim).filter(|value| !value.is_empty()) {
            Some(value) => {
                let encryption_key = self
                    .key_manager
                    .derive_encryption_key(self.current_key_version)?;
                encrypt_bound(
                    value.as_bytes(),
                    &encryption_key,
                    &field_aad("optional-field", self.current_key_version),
                )
                .map(Some)
            },
            None => Ok(None),
        }
    }

    pub fn decrypt_optional_field(
        &self,
        encrypted: Option<&[u8]>,
        key_version: i32,
    ) -> AppResult<Option<String>> {
        let Some(encrypted) = encrypted else {
            return Ok(None);
        };

        let version = key_version.max(1) as u32;
        let encryption_key = self.key_manager.derive_encryption_key(version)?;
        let plaintext = decrypt_field(encrypted, &encryption_key, version, "optional-field")?;

        String::from_utf8(plaintext)
            .map(Some)
            .map_err(|_| AppError::Internal("decrypted field is not valid UTF-8".to_string()))
    }

    /// The blind index of an email, the same value the register flow stores.
    ///
    /// The search of an email is exact by design: the value is encrypted and
    /// only the HMAC index exists, so a fragment cannot be matched.
    pub fn email_blind_index(&self, email: &str) -> AppResult<Vec<u8>> {
        let normalized = crate::utils::email::normalize_email(email)
            .ok_or_else(|| AppError::Validation("invalid email".to_string()))?;

        blind_index(&normalized, self.key_manager.blind_index_key())
    }

    fn protect_normalized_value(
        &self,
        normalized: &str,
        purpose: &str,
    ) -> AppResult<ProtectedValue> {
        let blind_index = blind_index(normalized, self.key_manager.blind_index_key())?;
        let encryption_key = self
            .key_manager
            .derive_encryption_key(self.current_key_version)?;
        let encrypted = encrypt_bound(
            normalized.as_bytes(),
            &encryption_key,
            &field_aad(purpose, self.current_key_version),
        )?;

        Ok(ProtectedValue {
            blind_index,
            encrypted,
            key_version: self.current_key_version as i32,
        })
    }

    pub fn decrypt_user_email(&self, user: &User) -> AppResult<String> {
        let key_version = user.encryption_key_version.max(1) as u32;
        let encryption_key = self.key_manager.derive_encryption_key(key_version)?;
        let plaintext = decrypt_field(
            &user.email_encrypted,
            &encryption_key,
            key_version,
            "user-email",
        )?;

        String::from_utf8(plaintext)
            .map_err(|_| AppError::Internal("decrypted email is not valid UTF-8".to_string()))
    }

    /// Decrypt an email given its raw encrypted bytes and key version.
    ///
    /// Used by paginated list queries that fetch raw columns via `sql_query`
    /// instead of full `User` model instances, avoiding full-table-scan.
    pub fn decrypt_email_fields(
        &self,
        email_encrypted: &[u8],
        encryption_key_version: i32,
    ) -> AppResult<String> {
        let key_version = encryption_key_version.max(1) as u32;
        let encryption_key = self.key_manager.derive_encryption_key(key_version)?;
        let plaintext = decrypt_field(email_encrypted, &encryption_key, key_version, "user-email")?;

        String::from_utf8(plaintext)
            .map_err(|_| AppError::Internal("decrypted email is not valid UTF-8".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::SecurityService;
    use crate::config::test_config::test_config;

    #[test]
    fn email_blind_index_is_deterministic() {
        let security = SecurityService::from_config(&test_config()).unwrap();
        let first = security.protect_email(" User@Example.com ").unwrap();
        let second = security.protect_email("user@example.com").unwrap();

        assert_eq!(first.blind_index, second.blind_index);
        assert_ne!(first.encrypted, second.encrypted);
    }

    #[test]
    fn different_emails_generate_different_blind_indexes() {
        let security = SecurityService::from_config(&test_config()).unwrap();
        let first = security.protect_email("alice@example.com").unwrap();
        let second = security.protect_email("bob@example.com").unwrap();

        assert_ne!(first.blind_index, second.blind_index);
    }

    #[test]
    fn cpf_blind_index_is_deterministic_after_normalization() {
        let security = SecurityService::from_config(&test_config()).unwrap();
        let first = security.protect_cpf("123.456.789-00").unwrap();
        let second = security.protect_cpf("12345678900").unwrap();

        assert_eq!(first.blind_index, second.blind_index);
        assert_ne!(first.encrypted, second.encrypted);
    }

    #[test]
    fn phone_blind_index_is_deterministic_after_normalization() {
        let security = SecurityService::from_config(&test_config()).unwrap();
        let first = security.protect_phone("+55 (11) 99999-0000").unwrap();
        let second = security.protect_phone("5511999990000").unwrap();

        assert_eq!(first.blind_index, second.blind_index);
        assert_ne!(first.encrypted, second.encrypted);
    }

    #[test]
    fn bound_email_round_trips_legacy_reads_and_transplants_fail() {
        let security = SecurityService::from_config(&test_config()).unwrap();
        let protected = security.protect_email("bound@example.com").unwrap();

        assert_eq!(
            security
                .decrypt_email_fields(&protected.encrypted, protected.key_version)
                .unwrap(),
            "bound@example.com"
        );

        // A pre-AAD row (unbound cipher under the same derived key) still
        // reads through the legacy fallback.
        let key = security
            .key_manager
            .derive_encryption_key(protected.key_version as u32)
            .unwrap();
        let legacy = crate::security::encryption::encrypt(b"legacy@example.com", &key).unwrap();
        assert_eq!(
            security
                .decrypt_email_fields(&legacy, protected.key_version)
                .unwrap(),
            "legacy@example.com"
        );

        // The bound email ciphertext does not open as another field.
        assert!(
            security
                .decrypt_optional_field(Some(&protected.encrypted), protected.key_version)
                .is_err(),
            "an email ciphertext transplanted into another field must not open"
        );
    }

    #[test]
    fn optional_field_encrypt_decrypt_round_trip_works() {
        let security = SecurityService::from_config(&test_config()).unwrap();

        let encrypted = security
            .encrypt_optional_field(Some("  +55 11 99999-0000  "))
            .unwrap();
        let decrypted = security
            .decrypt_optional_field(encrypted.as_deref(), 1)
            .unwrap();

        assert_eq!(decrypted.as_deref(), Some("+55 11 99999-0000"));
    }
}
