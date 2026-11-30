-- The recording machine passes to the case's second user, so the machine owner's session cookie
-- mints on a machine it does not own. The case runs on its own daemon, so no other case sees it.
UPDATE machines SET owner_user_id = '90b59702-7151-5a43-b72c-1bf19ebe4358'
WHERE id = '21000000-0000-4000-8000-000000000002';
