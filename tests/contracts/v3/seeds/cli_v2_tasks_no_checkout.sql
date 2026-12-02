-- A synthetic project that no machine has a checkout of, and the closed task #4 (with the git
-- fixture's commit linked) moved into it. With no registered main checkout nothing can have
-- landed, so an unlink of that commit proceeds. Applied after the task fixture, which removes
-- this project's tasks again for the next case.
INSERT INTO projects (id, name)
VALUES ('c2000000-0000-4000-8000-0000000000f0', 'cli-v2-no-checkout')
ON CONFLICT (id) DO NOTHING;
UPDATE tasks
SET project_id = 'c2000000-0000-4000-8000-0000000000f0'
WHERE id = 'c2000000-0000-4000-8000-000000000004';
