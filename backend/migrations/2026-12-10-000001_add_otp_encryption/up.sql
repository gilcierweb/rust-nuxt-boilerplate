ALTER TABLE users
ADD COLUMN otp_key_version INTEGER NOT NULL DEFAULT 1;

-- Legacy plaintext values are converted in a separate key-holding migration
-- step (`rekey_otp_secrets`), because database SQL cannot read TOTP_ENCRYPTION_KEY.
