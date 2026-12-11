-- Many-to-many relation between roles and permissions
CREATE TABLE roles_permissions (
    role_id       UUID NOT NULL REFERENCES roles(id) ON DELETE CASCADE,
    permission_id UUID NOT NULL REFERENCES permissions(id) ON DELETE CASCADE,
    -- Deny aware effect on the link: 0 = can, 1 = cannot (SMALLINT enum in
    -- the model, the database does not validate the value list).
    effect        SMALLINT NOT NULL DEFAULT 0,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (role_id, permission_id)
);

CREATE INDEX idx_roles_permissions_role ON roles_permissions (role_id);
CREATE INDEX idx_roles_permissions_permission ON roles_permissions (permission_id);
