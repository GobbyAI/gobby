//! The graph queue of a served daemon, whose only model is an installed command-line program.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::thread;
use std::time::{Duration, Instant};

use gobby_core::config::FalkorConfig;
use gobby_test_support::ports::ephemeral_port;
use uuid::Uuid;

use super::backend_change::{create, install_writer, writer};
use super::read_tools::configure_graph;
use super::{memory_options, wait_for_memory_admission};
use crate::common::gw2_harness::GatewayHarness;

/// The queue runs once a minute here; the first pass may come before Memory is admitted.
const TWO_PASSES: Duration = Duration::from_secs(150);

/// Answers that the memory names no entity, so the entry completes without a graph store.
const CODEX: &str = r#"#!/bin/sh
[ "$GOBBY_HOOKS_DISABLED" = 1 ] || exit 2
while [ "$#" -gt 0 ]; do
  if [ "$1" = --output-last-message ]; then
    /bin/cat >/dev/null
    printf '{"entities":[]}' > "$2"
    exit 0
  fi
  shift
done
exit 1
"#;

#[test]
fn a_pending_memory_leaves_the_graph_queue_through_the_installed_codex() {
    let programs = tempfile::tempdir().expect("program folder");
    let codex = programs.path().join("codex");
    fs::write(&codex, CODEX).expect("write the Codex stand-in");
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o700)).expect("make it executable");
    let port = ephemeral_port().expect("a port without a graph store");
    let runtime = tokio::runtime::Runtime::new().expect("settings runtime");
    let options = memory_options(true, move |context| {
        let unused = FalkorConfig {
            host: "127.0.0.1".to_owned(),
            port,
            password: Some("synthetic-unused-queue-password".to_owned()),
        };
        configure_graph(
            context,
            Some((&unused, "unused_queue", port)),
            None,
            &runtime,
        )
        .map_err(|error| error.to_string())?;
        postgres::Client::connect(context.database_url, postgres::NoTls)
            .and_then(|mut database| {
                database.batch_execute(
                    r#"INSERT INTO config_store (key, value) VALUES
                         ('knowledge_graph_queue.interval_minutes', '1'),
                         ('memory.kg.candidates', '["codex/fixture-model"]')
                       ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;
                       INSERT INTO prompts (id, name, content, variables, scope) VALUES
                         (gen_random_uuid(), 'memory/extract_entities', '{{ content }}', '{}', 'global'),
                         (gen_random_uuid(), 'memory/extract_relations', '{{ content }} {{ entities }}', '{}', 'global'),
                         (gen_random_uuid(), 'memory/delete_relations', '{{ existing_relations }} {{ new_relations }}', '{}', 'global')
                       ON CONFLICT DO NOTHING"#,
                )
            })
            .map_err(|error| error.to_string())
    });
    let daemon = GatewayHarness::start_with_programs(options, &[], programs.path());
    wait_for_memory_admission(&daemon);
    let definition = install_writer(&daemon);
    let agent = writer(&daemon, &definition);
    let content = format!("Waiting for the graph {}", Uuid::new_v4());
    let memory = create(&daemon, &agent, &agent.session_id, &content, false);

    let begun = Instant::now();
    loop {
        let rows = daemon.query(
            "SELECT graph_status, graph_attempts FROM memories WHERE id = $1::text::uuid",
            &[&memory],
        );
        let state: (String, i32) = (rows[0].get(0), rows[0].get(1));
        if state == ("completed".to_owned(), 0) {
            break;
        }
        // Each pass logs one line per entry it could not finish: its ID, status and error class.
        assert!(
            begun.elapsed() < TWO_PASSES,
            "the entry stayed in the queue: {state:?}; its passes: {:#?}",
            fs::read_to_string(daemon.gobby_home().join("logs/daemon.log"))
                .unwrap_or_else(|error| format!("Graph queue log unreadable: {error}"))
                .lines()
                .filter(|line| line.contains("Graph queue"))
                .collect::<Vec<_>>()
        );
        thread::sleep(Duration::from_millis(500));
    }
    daemon.teardown();
}
