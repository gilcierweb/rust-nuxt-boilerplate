DROP INDEX uq_roles_name;
CREATE UNIQUE INDEX uq_roles_scope ON roles
  (name, COALESCE(resource_type, ''), COALESCE(resource_id, '00000000-0000-0000-0000-000000000000'::uuid));
