CREATE TABLE api_keys (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    label VARCHAR(255) NOT NULL,
    key_digest CHAR(64) NOT NULL UNIQUE,
    -- ApiKeyScope discriminant (Full=0, Proxy=1, Metrics=2, Docs=3). The
    -- Rust enum is the source of truth; the database does not validate
    -- the list, per the project enum convention.
    scope SMALLINT NOT NULL DEFAULT 0,
    expires_at TIMESTAMPTZ,
    revoked_at TIMESTAMPTZ,
    last_used_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
