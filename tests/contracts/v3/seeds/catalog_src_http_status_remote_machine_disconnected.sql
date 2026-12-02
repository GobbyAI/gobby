-- A second machine owned by the seeding machine's owner.
INSERT INTO machines (id, owner_user_id)
SELECT 'a38a35af-c75b-5c75-8f29-335b423e33a7', owner_user_id FROM machines
WHERE id = (SELECT machine_id FROM project_checkouts WHERE project_id = 'b5447540-2b16-57fb-bd90-62d614fe5a72');
-- That machine's checkout of the case project.
INSERT INTO project_checkouts (machine_id, project_id, root_path)
VALUES ('a38a35af-c75b-5c75-8f29-335b423e33a7', 'b5447540-2b16-57fb-bd90-62d614fe5a72', '/synthetic/remote/checkout');
