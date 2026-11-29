-- The case project is soft-deleted before the request; its checkout row stays.
UPDATE projects SET deleted_at = '2026-01-01T00:00:00Z' WHERE id = '373dda45-a1c4-581b-bb70-28559aa8b20e';
