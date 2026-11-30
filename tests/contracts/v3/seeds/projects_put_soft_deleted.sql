-- The case project is soft-deleted before the request; its checkout row stays.
UPDATE projects SET deleted_at = '2026-01-01T00:00:00Z' WHERE id = '1204b047-63a3-5582-a338-b735d5def799';
