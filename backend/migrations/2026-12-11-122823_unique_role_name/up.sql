-- A role name answers exactly one role, in any scope: the ability builder
-- resolves a role by its name, so the (name, scope) uniqueness of
-- uq_roles_scope is tightened to the name alone, matching the guard the
-- API already enforces. Fails with the native Postgres error when a
-- deployment holds duplicate named roles that must be merged manually.
CREATE UNIQUE INDEX uq_roles_name ON roles (name);
DROP INDEX uq_roles_scope;
