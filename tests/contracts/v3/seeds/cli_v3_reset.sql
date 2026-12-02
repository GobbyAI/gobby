-- The cli_v3 family's reset, applied before a case's other SQL seeds. The family shares one
-- daemon, so every row a V3 seed or case wrote goes first and each case sees only what its own
-- seeds add, whatever ran before it. The harness project, its checkouts and the isolated
-- daemon's machine stay. Only V3 seeds and cases write merge state, worktrees, clones and agent
-- runs on the family daemon, so those tables are emptied whole: that also removes the rows a case
-- created under an id of its own (a merge resolution, a created worktree). Sessions, the foreign
-- machine and the workspace rows go by their synthetic ids and names.
DELETE FROM merge_conflicts;
DELETE FROM merge_resolutions;
DELETE FROM worktrees;
DELETE FROM clones;
DELETE FROM agent_runs;
DELETE FROM sessions WHERE id::text LIKE 'a3110000-%';
DELETE FROM machines WHERE id = 'a3110000-0000-4000-8000-0000000000f1';
DELETE FROM workspace_panes WHERE id::text LIKE 'a3110000-%';
DELETE FROM workspace_tabs WHERE id::text LIKE 'a3110000-%';
DELETE FROM terminals WHERE id::text LIKE 'a3110000-%';
DELETE FROM workspaces
WHERE machine_id = '21000000-0000-4000-8000-000000000002'
  AND name IN ('synthetic-cli-workspace', 'synthetic-workspace');
