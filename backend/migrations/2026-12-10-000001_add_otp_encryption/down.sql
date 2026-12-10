-- Schema rollback only. Encrypted otp_secret values require a separately
-- verified key-holding restore/rekey procedure before downgrading readers.
ALTER TABLE users
DROP COLUMN IF EXISTS otp_key_version;
