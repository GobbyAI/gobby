use axum::Router;
use axum::http::StatusCode;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::falkor_store::IsolatedFalkor;
use serde_json::{Value, json};

mod fixture;
pub use fixture::*;
pub mod projection;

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

pub fn recorded_case(raw: &str) -> (String, StatusCode, Value) {
    let case: Value = serde_json::from_str(raw).expect("recorded graph case");
    let request = &case["request"];
    let query: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(
            request["query"]
                .as_object()
                .expect("recorded query")
                .iter()
                .map(|(key, value)| (key, value.as_str().expect("query string"))),
        )
        .finish();
    let path = request["path"].as_str().expect("recorded path");
    let status = case["response"]["status"]
        .as_u64()
        .expect("recorded status");
    (
        format!("{path}?{query}"),
        StatusCode::from_u16(u16::try_from(status).expect("HTTP status width"))
            .expect("recorded HTTP status"),
        case["response"]["body"].clone(),
    )
}

pub async fn answer(router: &mut Router, uri: &str) -> (StatusCode, Value) {
    answer_request(router, admitted_get(uri)).await
}
