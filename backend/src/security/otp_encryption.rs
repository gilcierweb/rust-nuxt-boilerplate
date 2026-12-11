use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::errors::{AppError, AppResult};
use crate::security::encryption::{decrypt, encrypt};

pub const OTP_ENCRYPTION_KEY_ENV: &str = "TOTP_ENCRYPTION_KEY";
pub const OTP_ENCRYPTION_KEY_VERSION_ENV: &str = "TOTP_ENCRYPTION_KEY_VERSION";
pub const OTP_ENCRYPTION_PREVIOUS_KEYS_ENV: &str = "TOTP_ENCRYPTION_PREVIOUS_KEYS";

const CIPHERTEXT_PREFIX: &str = "enc:v1:";

#[derive(Clone)]
pub struct OtpEncryption {
    keys: BTreeMap<u32, [u8; 32]>,
    current_version: u32,
}

impl OtpEncryption {
    pub fn from_env() -> AppResult<Self> {
        let current_version = match read_value(OTP_ENCRYPTION_KEY_VERSION_ENV) {
            Some(value) if !value.trim().is_empty() => {
                value.trim().parse::<u32>().map_err(|_| {
                    AppError::Internal(format!(
                        "{OTP_ENCRYPTION_KEY_VERSION_ENV} must be a positive integer"
                    ))
                })?
            },
            _ => 1,
        };

        let current_key_base64 = read_value(OTP_ENCRYPTION_KEY_ENV)
            .ok_or_else(|| AppError::Internal(format!("{OTP_ENCRYPTION_KEY_ENV} is required")))?;

        Self::build(
            current_version,
            &current_key_base64,
            read_value(OTP_ENCRYPTION_PREVIOUS_KEYS_ENV).as_deref(),
        )
    }

    /// Build the cipher from injected config material (the application
    /// path), with the same validation `from_env` applies to the
    /// environment. The rekey binary keeps using `from_env`.
    pub fn from_config(config: &crate::config::AppConfig) -> AppResult<Self> {
        if config.totp_encryption_key.trim().is_empty() {
            return Err(AppError::Internal(format!(
                "{OTP_ENCRYPTION_KEY_ENV} is required"
            )));
        }

        Self::build(
            config.totp_encryption_key_version,
            &config.totp_encryption_key,
            if config.totp_encryption_previous_keys.trim().is_empty() {
                None
            } else {
                Some(config.totp_encryption_previous_keys.as_str())
            },
        )
    }

    fn build(
        current_version: u32,
        current_key_base64: &str,
        previous_keys_raw: Option<&str>,
    ) -> AppResult<Self> {
        if current_version == 0 {
            return Err(AppError::Internal(format!(
                "{OTP_ENCRYPTION_KEY_VERSION_ENV} must be a positive integer"
            )));
        }

        let current_key = key_from_base64(current_key_base64, OTP_ENCRYPTION_KEY_ENV)?;

        let mut keys = BTreeMap::new();
        if let Some(previous_keys) = previous_keys_raw {
            for entry in previous_keys
                .split(',')
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
            {
                let (version, encoded_key) = entry.split_once('=').ok_or_else(|| {
                    AppError::Internal(format!(
                        "{OTP_ENCRYPTION_PREVIOUS_KEYS_ENV} entries must be version=base64key"
                    ))
                })?;
                let version = version.trim().parse::<u32>().map_err(|_| {
                    AppError::Internal(format!(
                        "{OTP_ENCRYPTION_PREVIOUS_KEYS_ENV} versions must be positive integers"
                    ))
                })?;
                if version == 0 {
                    return Err(AppError::Internal(format!(
                        "{OTP_ENCRYPTION_PREVIOUS_KEYS_ENV} versions must be positive integers"
                    )));
                }
                let key = key_from_base64(encoded_key.trim(), OTP_ENCRYPTION_PREVIOUS_KEYS_ENV)?;
                keys.insert(version, key);
            }
        }
        keys.insert(current_version, current_key);

        Ok(Self {
            keys,
            current_version,
        })
    }

    #[cfg(test)]
    fn for_tests(current_version: u32, key: &[u8]) -> Self {
        let key: [u8; 32] = key.try_into().expect("32-byte test key");
        let mut keys = BTreeMap::new();
        keys.insert(current_version, key);
        Self {
            keys,
            current_version,
        }
    }

    pub fn current_version(&self) -> u32 {
        self.current_version
    }

    pub fn is_encrypted(stored: &str) -> bool {
        stored.starts_with(CIPHERTEXT_PREFIX)
    }

    pub fn encrypt(&self, plaintext_secret: &str) -> AppResult<String> {
        let key = self.key_for_version(self.current_version)?;
        let encrypted = encrypt(plaintext_secret.as_bytes(), key)?;
        Ok(format!("{CIPHERTEXT_PREFIX}{}", STANDARD.encode(encrypted)))
    }

    pub fn decrypt_stored(&self, stored: &str, key_version: i32) -> AppResult<String> {
        let Some(encoded) = stored.strip_prefix(CIPHERTEXT_PREFIX) else {
            // Safe migration window: rekey converts legacy plaintext. Once the
            // rekey command has run, no plaintext remains in this column.
            return Ok(stored.to_string());
        };

        let version = u32::try_from(key_version)
            .ok()
            .filter(|version| *version > 0)
            .ok_or_else(|| AppError::Internal("invalid OTP key version".to_string()))?;
        let encrypted = STANDARD
            .decode(encoded)
            .map_err(|_| AppError::Internal("invalid encrypted OTP secret".to_string()))?;
        let plaintext = decrypt(&encrypted, self.key_for_version(version)?)?;
        String::from_utf8(plaintext)
            .map_err(|_| AppError::Internal("decrypted OTP secret is not valid UTF-8".to_string()))
    }

    pub fn reencrypt(&self, stored: &str, key_version: i32) -> AppResult<String> {
        let plaintext = self.decrypt_stored(stored, key_version)?;
        self.encrypt(&plaintext)
    }

    fn key_for_version(&self, version: u32) -> AppResult<&[u8; 32]> {
        self.keys.get(&version).ok_or_else(|| {
            AppError::Internal(format!(
                "OTP encryption key version {version} is unavailable"
            ))
        })
    }
}

fn read_value(name: &str) -> Option<String> {
    if let Some(value) =
        crate::config::app_config::secret_from_files_with(name, |key: &str| std::env::var(key).ok())
        && !value.trim().is_empty()
    {
        return Some(value);
    }

    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn key_from_base64(encoded: &str, variable: &str) -> AppResult<[u8; 32]> {
    let decoded = STANDARD
        .decode(encoded.trim())
        .map_err(|_| AppError::Internal(format!("{variable} must be valid base64")))?;
    decoded
        .try_into()
        .map_err(|_| AppError::Internal(format!("{variable} must decode to 32 bytes")))
}

#[cfg(test)]
mod tests {
    use super::OtpEncryption;

    #[test]
    fn rotates_to_new_key_version_and_reencrypts_existing_values() {
        let old_key = [7_u8; 32];
        let new_key = [8_u8; 32];
        let old_encryption = OtpEncryption::for_tests(1, &old_key);
        let encrypted_v1 = old_encryption.encrypt("JBSWY3DPEHPK3PXP").unwrap();

        let mut rotated = OtpEncryption::for_tests(2, &new_key);
        rotated.keys.insert(1, old_key);
        assert_eq!(
            rotated.decrypt_stored(&encrypted_v1, 1).unwrap(),
            "JBSWY3DPEHPK3PXP"
        );

        let encrypted_v2 = rotated.reencrypt(&encrypted_v1, 1).unwrap();
        let current_only = OtpEncryption::for_tests(2, &new_key);
        assert_eq!(
            current_only.decrypt_stored(&encrypted_v2, 2).unwrap(),
            "JBSWY3DPEHPK3PXP"
        );
        assert!(old_encryption.decrypt_stored(&encrypted_v2, 2).is_err());
    }

    #[test]
    fn accepts_legacy_plaintext_only_for_migration_and_rekeys_it() {
        let encryption = OtpEncryption::for_tests(1, &[9_u8; 32]);
        let legacy = "JBSWY3DPEHPK3PXP";
        assert_eq!(encryption.decrypt_stored(legacy, 1).unwrap(), legacy);

        let encrypted = encryption.reencrypt(legacy, 1).unwrap();
        assert!(encrypted.starts_with("enc:v1:"));
        assert!(!encrypted.contains(legacy));
    }

    #[test]
    fn rejects_tampered_ciphertext_and_a_different_key() {
        let encryption = OtpEncryption::for_tests(1, &[10_u8; 32]);
        let encrypted = encryption.encrypt("JBSWY3DPEHPK3PXP").unwrap();
        let tampered = format!("{encrypted}x");
        assert!(encryption.decrypt_stored(&tampered, 1).is_err());

        let different_key = OtpEncryption::for_tests(1, &[11_u8; 32]);
        assert!(different_key.decrypt_stored(&encrypted, 1).is_err());
    }

    #[test]
    fn encrypted_otp_secret_round_trip_and_key_version() {
        let encryption = OtpEncryption::for_tests(1, b"01234567890123456789012345678901");

        let encrypted = encryption.encrypt("JBSWY3DPEHPK3PXP").unwrap();
        assert!(encrypted.starts_with("enc:v1:"));
        assert!(!encrypted.contains("JBSWY3DPEHPK3PXP"));
        assert_eq!(encryption.current_version(), 1);
        assert_eq!(
            encryption.decrypt_stored(&encrypted, 1).unwrap(),
            "JBSWY3DPEHPK3PXP"
        );
    }
}
