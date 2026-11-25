-- The case project is soft-deleted before the request; its checkout row stays.
UPDATE projects SET deleted_at = '2026-01-01T00:00:00Z' WHERE id = '65b410ce-bf85-586e-af04-d49d075ed632';
