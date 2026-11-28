-- After the task fixture, the standalone task #6 is removed, so restoring the backup the family's
-- backup case wrote into the project directory brings back exactly that one task.
DELETE FROM tasks WHERE id = 'c2000000-0000-4000-8000-000000000006';
