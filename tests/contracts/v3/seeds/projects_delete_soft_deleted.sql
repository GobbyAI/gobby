-- The case project is soft-deleted before the request; its checkout row stays.
UPDATE projects SET deleted_at = '2026-01-01T00:00:00Z' WHERE id = 'b8ec89e4-4634-5945-b4e3-930536414cd4';
