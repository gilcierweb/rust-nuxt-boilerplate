-- Your SQL goes here
-- ROLES 
CREATE TABLE roles (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    name            VARCHAR(50)  NOT NULL,
    resource_type   VARCHAR(255),
    resource_id     UUID,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_roles_name_resource ON roles (name, resource_type, resource_id);

-- A role name answers exactly one role, in any scope: the ability builder
-- resolves a role by its name, so a shared name would answer two roles.
CREATE UNIQUE INDEX uq_roles_name ON roles (name);

-- SEED: Default roles 
INSERT INTO roles (name) VALUES
    ('admin'),
    ('moderator'),
    ('creator'),
    ('subscriber'),
    ('agency'),
    ('support');