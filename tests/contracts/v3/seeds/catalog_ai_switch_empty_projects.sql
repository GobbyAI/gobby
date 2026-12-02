-- Exercise generation rollover with empty collections, independent of the bundled tool inventory.
UPDATE projects SET deleted_at = CURRENT_TIMESTAMP WHERE deleted_at IS NULL;
