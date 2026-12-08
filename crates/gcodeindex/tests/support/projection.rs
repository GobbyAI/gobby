use gobby_core::config::{CODE_GRAPH_NAME, FalkorConfig};
use gobby_core::falkor::GraphClient;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::falkor_store::IsolatedFalkor;
use serde_json::{Value, json};

use super::{Fixture, HUB};

impl Fixture {
    pub fn projected_checkout(&self, falkor: &IsolatedFalkor) -> String {
        let mut client =
            connect_readwrite_without_grant(self.database().url()).expect("fixture database");
        let checkout = self.home(true).join("checkout");
        let project: String = client.query_one(
            "INSERT INTO code_indexed_projects (id) VALUES (gen_random_uuid()) RETURNING id::text",
            &[],
        ).expect("seed projected project").get(0);
        client
            .execute(
                "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[
                    &HUB,
                    &project,
                    &checkout.to_str().expect("fixture checkout path"),
                ],
            )
            .expect("seed projected project selector");
        let manifest: Value =
            serde_json::from_str(include_str!("../../../../tests/contracts/v3/manifest.json"))
                .expect("REC manifest");
        let files = manifest["startup"]["code_index"]["code_index_project"]["files"]
            .as_object()
            .expect("REC code index checkout files");
        for (path, contents) in files {
            std::fs::write(checkout.join(path), contents.as_str().expect("REC source"))
                .expect("write REC source");
            client.execute(
                "INSERT INTO code_indexed_files (id, project_id, file_path, language, content_hash)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2, 'python', $2)",
                &[&project, &path],
            ).expect("seed projected file");
            client.execute(
                "INSERT INTO code_indexed_file_states (machine_id, project_id, file_path, content_hash)
                 VALUES ($1::text::uuid, $2::text::uuid, $3, $3)",
                &[&HUB, &project, &path],
            ).expect("seed projected file selector");
        }
        for (id, path, name, line) in [
            ("15f89f8e-c2b8-5a2e-92a7-019763efa806", "main.py", "main", 8),
            (
                "167ee82f-f4ad-5eda-9168-c928ec4892a4",
                "main.py",
                "count_words",
                4,
            ),
            (
                "7f3eff5b-d41f-51ce-a84e-8b3bb3a420c6",
                "util.py",
                "tokenize",
                5,
            ),
            (
                "57b2ad1d-6d79-593b-8f09-fa87a01bb9a8",
                "util.py",
                "normalize",
                1,
            ),
        ] {
            client
                .execute(
                    "INSERT INTO code_symbols
                    (id, project_id, file_path, name, qualified_name, kind, language,
                     byte_start, byte_end, line_start, line_end, file_content_hash, content_hash)
                 VALUES ($1::text::uuid, $2::text::uuid, $3, $4, $4, 'function', 'python',
                         0, 1, $5, $5, $3, $1)",
                    &[&id, &project, &path, &name, &line],
                )
                .expect("seed recorded path symbol");
        }
        self.publish_falkor(falkor);
        project
    }

    pub fn publish_falkor(&self, falkor: &IsolatedFalkor) {
        let mut client =
            connect_readwrite_without_grant(self.database().url()).expect("fixture database");
        let service = json!({
            "databases.falkordb.host": falkor.host,
            "databases.falkordb.port": falkor.port,
            "databases.falkordb.password": falkor.password,
        });
        client.execute(
            "UPDATE config_active_state
             SET state = jsonb_set(state, '{active_values}', state->'active_values' || $2::text::jsonb)
             WHERE deployment_token = $1",
            &[&gobby_core::grant::deployment_token(self.home(true)), &service.to_string()],
        ).expect("publish isolated Falkor config");
    }
}

pub struct Projection<'a> {
    client: GraphClient,
    project: &'a str,
}

impl<'a> Projection<'a> {
    pub fn new(project: &'a str, falkor: IsolatedFalkor) -> Self {
        let client = GraphClient::from_config(
            &FalkorConfig {
                host: falkor.host,
                port: falkor.port,
                password: Some(falkor.password),
            },
            CODE_GRAPH_NAME,
        )
        .expect("connect to isolated code graph");
        let mut projection = Self { client, project };
        projection.seed();
        projection
    }

    fn seed(&mut self) {
        let project = self.project;
        // Reconstruct the recorded projection from the REC code_index checkout.
        // The recorded center uses the fallback symbol ID. Its endpoint stamp
        // admits calls without a matching definition stamp for the center read.
        self.client
            .query(
                &format!(
                    "CREATE
                    (app:CodeFile {{project: '{project}', path: 'main.py'}}),
                    (lib:CodeFile {{project: '{project}', path: 'util.py'}}),
                    (module:CodeModule {{project: '{project}', name: 'util'}}),
                    (count:CodeSymbol {{project: '{project}',
                        id: '167ee82f-f4ad-5eda-9168-c928ec4892a4', name: 'count_words',
                        kind: 'function', file_path: 'main.py', file_content_hash: 'main.py',
                        version_file_path: 'main.py', version_content_hash: 'main.py',
                        line_start: 4}}),
                    (main:CodeSymbol {{project: '{project}',
                        id: '15f89f8e-c2b8-5a2e-92a7-019763efa806', name: 'main',
                        kind: 'function', file_path: 'main.py', file_content_hash: 'main.py',
                        line_start: 8}}),
                    (tokenize:CodeSymbol {{project: '{project}',
                        id: '7f3eff5b-d41f-51ce-a84e-8b3bb3a420c6', name: 'tokenize',
                        kind: 'function', file_path: 'util.py',
                        version_file_path: 'util.py', version_content_hash: 'util.py',
                        line_start: 5}}),
                    (normalize:CodeSymbol {{project: '{project}',
                        id: '57b2ad1d-6d79-593b-8f09-fa87a01bb9a8', name: 'normalize',
                        kind: 'function', file_path: 'util.py', file_content_hash: 'util.py',
                        version_file_path: 'util.py', version_content_hash: 'util.py',
                        line_start: 1}}),
                    (len:UnresolvedCallee {{project: '{project}',
                        id: 'c723f6b3-5e06-54ea-86f6-5a94943b704e', name: 'len'}}),
                    (split:UnresolvedCallee {{project: '{project}',
                        id: '94e3ed02-bf84-5ff1-9118-5395bdd4ea7f', name: 'split'}}),
                    (lower:UnresolvedCallee {{project: '{project}',
                        id: 'c0b4b0e0-82b8-5554-9c81-b6894f265d76', name: 'lower'}}),
                    (strip:UnresolvedCallee {{project: '{project}',
                        id: '75a0c3a1-d924-58b5-83f6-a89d088b047d', name: 'strip'}}),
                    (app)-[:IMPORTS {{content_hash: 'main.py', provenance: 'EXTRACTED',
                        confidence: 1.0, source_system: 'gcode',
                        source_file_path: 'main.py'}}]->(module),
                    (app)-[:DEFINES {{content_hash: 'main.py'}}]->(count),
                    (app)-[:DEFINES {{content_hash: 'main.py'}}]->(main),
                    (lib)-[:DEFINES {{content_hash: 'util.py'}}]->(tokenize),
                    (lib)-[:DEFINES {{content_hash: 'util.py'}}]->(normalize),
                    (count)-[:CALLS {{file: 'main.py', line: 5, content_hash: 'main.py'}}]->(tokenize),
                    (count)-[:CALLS {{file: 'main.py', line: 5, content_hash: 'main.py'}}]->(len),
                    (main)-[:CALLS {{file: 'main.py', line: 9, content_hash: 'main.py'}}]->(count),
                    (tokenize)-[:CALLS {{file: 'util.py', line: 6,
                        content_hash: 'util.py'}}]->(normalize),
                    (tokenize)-[:CALLS {{file: 'util.py', line: 6,
                        content_hash: 'util.py'}}]->(split),
                    (normalize)-[:CALLS {{file: 'util.py', line: 2,
                        content_hash: 'util.py'}}]->(lower),
                    (normalize)-[:CALLS {{file: 'util.py', line: 2,
                        content_hash: 'util.py'}}]->(strip)"
                ),
                None,
            )
            .expect("seed the isolated project graph");
    }
}

impl Drop for Projection<'_> {
    fn drop(&mut self) {
        let project = self.project;
        if let Err(error) = self.client.query(
            &format!("MATCH (n {{project: '{project}'}}) DETACH DELETE n"),
            None,
        ) {
            eprintln!("isolated graph fixture cleanup failed: {error}");
        }
    }
}
