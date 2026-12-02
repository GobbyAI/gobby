-- The reload also syncs the bundled tree into rule_definitions, so the case's delta reads this
-- view: every rule row with a synthetic name, in any scope, and nothing the bundled sync writes.
CREATE VIEW synthetic_tpl_rule_rows AS
SELECT id, project_id, name, description, enabled, enabled_pinned, priority, sources,
       definition_json, source, tags, deleted_at
FROM rule_definitions
WHERE name LIKE 'synthetic-%';
