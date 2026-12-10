# TOTP secret encryption

`users.otp_secret` stores an AES-256-GCM encrypted Base32 TOTP secret with a
random nonce. The stored value starts with `enc:v1:`. `users.otp_key_version`
identifies which separately configured key encrypts each secret.

`TOTP_ENCRYPTION_KEY` is a separate 32-byte random key encoded as Base64. It
must not reuse `MASTER_KEY`, `BLIND_INDEX_KEY`, `JWT_SECRET`, or another key.
Generate it without printing it into logs:

```bash
export TOTP_ENCRYPTION_KEY="$(openssl rand -base64 32)"
export TOTP_ENCRYPTION_KEY_VERSION=1
export TOTP_ENCRYPTION_PREVIOUS_KEYS=
```

The key is required when initializing or verifying two-factor authentication.
Other application paths do not require it. `TOTP_ENCRYPTION_KEY_FILE` can point
to a mounted secret when Docker secrets are enabled.

## Migration from legacy plaintext

Back up the database and current keys before migration. Never place key values
in committed files, shell transcripts, tickets, or logs. Set the secrets in the
production secret store, then run:

```bash
cd backend
diesel migration run
cargo run --bin rekey_otp_secrets
```

The Diesel CLI generated schema migration adds `otp_key_version`; it does not
perform cryptography in SQL. The `rekey_otp_secrets` command converts legacy unprefixed plaintext
and encrypted values with older key versions to the current key version. It
processes values in place with conditional updates, does not print secrets, and
stops on invalid ciphertext or unavailable old keys. Legacy plaintext remains
readable only during the migration window; run this command to complete the
migration.

Check only counts, never secret values:

```sql
SELECT count(*) FROM users
WHERE otp_secret IS NOT NULL
  AND otp_secret NOT LIKE 'enc:v1:%';

SELECT otp_key_version, count(*) FROM users
WHERE otp_secret IS NOT NULL
GROUP BY otp_key_version;
```

The first count must be zero after a successful rekey. Test sign-in with an
existing authenticator and a backup code. Do not test by printing `otp_secret`.

## Key rotation

Keep old keys until every encrypted secret has been rekeyed. With a currently
encrypted version 1 value, rotate to version 2 as follows, supplying real key
material only through the environment or secret store:

```bash
OLD_KEY="${TOTP_ENCRYPTION_KEY}"  # currently contains the version 1 key
NEW_KEY="$(openssl rand -base64 32)"  # output is captured, not printed
export TOTP_ENCRYPTION_KEY="${NEW_KEY}"
export TOTP_ENCRYPTION_KEY_VERSION=2
export TOTP_ENCRYPTION_PREVIOUS_KEYS="1=${OLD_KEY}"
```

Run `rekey_otp_secrets`. On successful completion, clear
`TOTP_ENCRYPTION_PREVIOUS_KEYS`, remove `OLD_KEY`, and restart workers. Keep
`TOTP_ENCRYPTION_KEY_VERSION` at the new version. The `version=base64` entries
in `TOTP_ENCRYPTION_PREVIOUS_KEYS` are comma-separated. Do not advance the
version before retaining the matching old key. Rekey is safe to rerun when no
concurrent secret replacement occurs; concurrent changes are skipped and can be
handled by rerunning.

## Rollback

Rolling back only the schema migration does not convert encrypted secrets to
plaintext. A downgrade to an application version that requires plaintext needs
a verified restore or separate key-holding rekey procedure. Keep database and
key backups together; a database backup without `TOTP_ENCRYPTION_KEY` cannot
recover encrypted TOTP secrets. Never destroy the last copy of an active key
until rekey and verification are complete.
