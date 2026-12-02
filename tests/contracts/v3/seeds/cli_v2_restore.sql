-- After the task fixture, the standalone task #6 is removed, so restoring the case's
-- seeded backup file brings back exactly that one task: its other record, #5, is no newer than the row.
DELETE FROM tasks WHERE id = 'c2000000-0000-4000-8000-000000000006';
