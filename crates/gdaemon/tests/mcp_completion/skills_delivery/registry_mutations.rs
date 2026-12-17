use super::{
    Backend, BackendTable, Hub, Json, SERVER, ToolKey, connect_readwrite_without_grant,
    descriptor_fixture, json, registry, selected_tool,
};

macro_rules! recording {
    ($case:literal) => {
        include_str!(concat!(
            "../../../../../tests/contracts/v3/catalog_skills_mcp_",
            $case,
            ".json"
        ))
    };
}

macro_rules! seed {
    ($case:literal) => {
        include_str!(concat!(
            "../../../../../tests/contracts/v3/seeds/catalog_skills_mcp_",
            $case,
            ".sql"
        ))
    };
}

#[test]
fn registry_mutation_descriptors_match_python() {
    let skills = descriptor_fixture("postgresql://fixture@127.0.0.1:1/fixture");
    let tools = registry(&skills);
    let fixtures = [
        ("remove_skill", recording!("schema_remove_skill")),
        ("restore_skill", recording!("schema_restore_skill")),
        ("update_skill", recording!("schema_update_skill")),
        (
            "move_skill_to_project",
            recording!("schema_move_skill_to_project"),
        ),
        (
            "move_skill_to_installed",
            recording!("schema_move_skill_to_installed"),
        ),
    ];
    let expected = fixtures.map(|(_, fixture)| {
        let recording: Json = serde_json::from_str(fixture).expect("the recorded descriptor");
        recording["response"]["result"]["structuredContent"]["tool"].clone()
    });
    let actual = fixtures.map(|(name, _)| {
        tools.tool(SERVER, name).map_or(Json::Null, |tool| {
            json!({"name": tool.name(), "description": tool.description(), "inputSchema": tool.input_schema()})
        })
    });
    assert_eq!(actual, expected, "all mutation descriptors match Python");
    let defaults = BackendTable::compiled_default(&tools);
    for (name, _) in fixtures {
        assert!(defaults.entries().any(|(key, backend)| {
            key == &ToolKey::new(SERVER, name) && backend == Backend::Proxy
        }));
    }
}

struct Replay {
    reply: Json,
    expected: Json,
    before: Json,
    after: Json,
}

fn skill_state(db: &mut postgres::Client) -> Json {
    let snapshot: String = db
        .query_one(
            "SELECT COALESCE(jsonb_object_agg(id, jsonb_build_object(
             'source', source, 'project', project_id, 'deleted', deleted_at IS NOT NULL,
             'description', description, 'content', content, 'updated_at', updated_at,
             'files', (SELECT jsonb_object_agg(path, deleted_at IS NOT NULL)
                       FROM skill_files WHERE skill_id = skills.id))), '{}'::jsonb)::text
         FROM skills",
            &[],
        )
        .expect("read isolated skill and file state")
        .get(0);
    serde_json::from_str(&snapshot).expect("decode isolated skill and file state")
}

fn replay(fixture: &str, sql: &str, projects: &[&str]) -> Replay {
    let hub = Hub::start();
    let mut db = connect_readwrite_without_grant(hub.run.url()).expect("connect the run database");
    for project in projects {
        db.execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $1)",
            &[project],
        )
        .expect("seed a recorded project identity");
    }
    db.batch_execute(sql).expect("seed the recorded skills");
    replay_seeded(fixture, &hub, &mut db)
}

fn replay_seeded(fixture: &str, hub: &Hub, db: &mut postgres::Client) -> Replay {
    let recording: Json = serde_json::from_str(fixture).expect("the Python mutation recording");
    let invocation = &recording["invocation"];
    let tool = invocation["tool"].as_str().expect("recorded tool name");
    let arguments = invocation["arguments"]
        .as_object()
        .expect("recorded call arguments")
        .clone();
    let before = skill_state(db);
    let skills = descriptor_fixture(hub.run.url());
    let (reply, _) = hub
        .runtime
        .block_on(selected_tool(&skills, tool, arguments));
    let response = &recording["response"];
    // The REST recorder wraps raw successful payloads. The gateway returns the payload.
    let expected = if response["success"] == true {
        response["result"].clone()
    } else {
        response.clone()
    };
    Replay {
        reply,
        expected,
        before,
        after: skill_state(db),
    }
}

#[test]
fn registry_remove_soft_deletes_skill_and_files() {
    let replay = replay(recording!("remove_skill_ok"), seed!("remove_skill_ok"), &[]);
    assert_eq!(replay.reply, replay.expected);
    let id = "4d566194-c6c2-5476-aad9-e378005d7244";
    assert_eq!(replay.before[id]["deleted"], false);
    assert_eq!(replay.after[id]["deleted"], true);
    let files = replay.after[id]["files"]
        .as_object()
        .expect("the owned file rows are retained");
    assert!(!files.is_empty());
    assert!(files.values().all(|deleted| deleted == true));
}

#[test]
fn registry_remove_unknown_matches_python() {
    let replay = replay(recording!("remove_skill_unknown"), "", &[]);
    assert_eq!(replay.reply, replay.expected);
    assert_eq!(replay.before, replay.after);
}

#[test]
fn registry_restore_reactivates_the_same_row() {
    let replay = replay(
        recording!("restore_skill_ok"),
        seed!("restore_skill_ok"),
        &[],
    );
    assert_eq!(replay.reply, replay.expected);
    let id = "392acc80-8c8b-5a6d-8db7-d33651fff3b2";
    assert_eq!(replay.before[id]["deleted"], true);
    assert_eq!(replay.after[id]["deleted"], false);
}

#[test]
fn registry_restore_live_slot_conflict_matches_python() {
    let replay = replay(
        recording!("restore_skill_live_slot_conflict"),
        seed!("restore_skill_live_slot_conflict"),
        &[],
    );
    assert_eq!(replay.reply, replay.expected);
    assert_eq!(replay.before, replay.after);
}

#[test]
fn registry_update_unknown_matches_python() {
    let replay = replay(recording!("update_skill_unknown"), "", &[]);
    assert_eq!(replay.reply, replay.expected);
    assert_eq!(replay.before, replay.after);
}

#[test]
fn registry_update_unchanged_local_source_matches_python() {
    let fixture = recording!("update_skill_local_refresh");
    let recording: Json = serde_json::from_str(fixture).expect("the Python refresh recording");
    let source = tempfile::tempdir().expect("create a private local skill source");
    let entry = source.path().join("SKILL.md");
    let recorded_source = recording["seed"][2]["file"]["text"]
        .as_str()
        .expect("recorded skill source");
    std::fs::write(&entry, recorded_source).expect("write the local fixture source");
    let source_path = entry.to_str().expect("temporary source path is UTF-8");
    let hub = Hub::start();
    let mut db = connect_readwrite_without_grant(hub.run.url()).expect("connect the run database");
    db.execute(
        "INSERT INTO skills (id, name, description, content, source_path, source_type,
                             project_id, source, metadata)
         VALUES ('4e000000-0000-4000-8000-000000000111', 'syn-a-29396c4e02',
                 'Synthetic local skill.', E'# Local\n\nOne.', $1, 'local',
                 $2::text::uuid, 'project', NULL)",
        &[&source_path, &super::DISPATCH_PROJECT],
    )
    .expect("seed a previously imported skill matching the fixture source");
    let replay = replay_seeded(fixture, &hub, &mut db);
    assert_eq!(replay.reply, replay.expected);
    assert_eq!(replay.before, replay.after);
}

#[test]
fn registry_move_to_project_preserves_row_identity() {
    let project = "414dc0af-4e15-588f-9922-2f0d17cfdd7a";
    let replay = replay(
        recording!("move_skill_to_project_ok_case"),
        seed!("move_skill_to_project_ok_case"),
        &[project],
    );
    assert_eq!(replay.reply, replay.expected);
    let id = "c0f95838-9937-5cc9-acfe-c4e2c5b456a8";
    assert_eq!(replay.before[id]["source"], "installed");
    assert_eq!(replay.after[id]["source"], "project");
    assert_eq!(replay.after[id]["project"], project);
}

#[test]
fn registry_move_to_installed_preserves_row_identity() {
    let project = "eeec2a26-ee70-59ef-a06c-e2663af4ff41";
    let replay = replay(
        recording!("move_skill_to_installed_ok"),
        seed!("move_skill_to_installed_ok"),
        &[project],
    );
    assert_eq!(replay.reply, replay.expected);
    let id = "9c4dcf8f-2d83-599a-b99f-17158b2c3b8e";
    assert_eq!(replay.before[id]["project"], project);
    assert_eq!(replay.after[id]["project"], Json::Null);
    assert_eq!(replay.after[id]["source"], "installed");
}

#[test]
fn registry_move_to_project_refuses_a_live_destination() {
    let replay = replay(
        recording!("move_skill_to_project_collision"),
        seed!("move_skill_to_project_collision"),
        &["c2549b80-8c40-5397-beb2-ec98a2b2d4ac"],
    );
    assert_eq!(replay.reply, replay.expected);
    assert_eq!(replay.before, replay.after);
}

#[test]
fn registry_move_to_installed_refuses_a_live_destination() {
    let replay = replay(
        recording!("move_skill_to_installed_collision"),
        seed!("move_skill_to_installed_collision"),
        &["dda19e17-beee-5b5d-8ae1-dec954303d12"],
    );
    assert_eq!(replay.reply, replay.expected);
    assert_eq!(replay.before, replay.after);
}

#[test]
fn registry_move_to_project_can_share_a_deleted_destination_slot() {
    let project = "56e28b53-b02e-5ede-a038-b62818fb0b00";
    let replay = replay(
        recording!("move_skill_to_project_soft_deleted_destination_slot"),
        seed!("move_skill_to_project_soft_deleted_destination_slot"),
        &[project],
    );
    assert_eq!(replay.reply, replay.expected);
    let moved = "0e2d8dd9-7289-51b7-a711-000000000131";
    let deleted = "0e2d8dd9-7289-51b7-a711-000000000132";
    assert_eq!(replay.after[moved]["project"], project);
    assert_eq!(replay.after[moved]["source"], "project");
    assert_eq!(replay.before[deleted], replay.after[deleted]);
    assert_eq!(replay.after[deleted]["deleted"], true);
}

#[test]
fn registry_move_to_installed_can_share_a_deleted_destination_slot() {
    let replay = replay(
        recording!("move_skill_to_installed_soft_deleted_destination_slot"),
        seed!("move_skill_to_installed_soft_deleted_destination_slot"),
        &["3d2efbf6-7f14-50cc-b9dc-7caf3472c7be"],
    );
    assert_eq!(replay.reply, replay.expected);
    let moved = "0e2d8dd9-7289-51b7-a711-000000000141";
    let deleted = "0e2d8dd9-7289-51b7-a711-000000000142";
    assert_eq!(replay.after[moved]["project"], Json::Null);
    assert_eq!(replay.after[moved]["source"], "installed");
    assert_eq!(replay.before[deleted], replay.after[deleted]);
    assert_eq!(replay.after[deleted]["deleted"], true);
}
