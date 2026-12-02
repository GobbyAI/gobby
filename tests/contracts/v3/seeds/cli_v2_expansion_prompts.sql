INSERT INTO prompts (id, name, content, scope)
VALUES
  ('c2000000-0000-4000-8000-00000000c121', 'synthetic-expansion/user', 'Compile the synthetic task.', 'global'),
  ('c2000000-0000-4000-8000-00000000c122', 'synthetic-expansion/system', 'Return a structured expansion for the fixture.', 'global')
ON CONFLICT (id) DO NOTHING;
