use gobby_core::config::{CODE_GRAPH_NAME, FalkorConfig};
use gobby_core::falkor::GraphClient;

pub struct Projection<'a> {
    client: GraphClient,
    project: &'a str,
}

impl<'a> Projection<'a> {
    pub fn new(project: &'a str, falkor: gobby_test_support::falkor_store::IsolatedFalkor) -> Self {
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
