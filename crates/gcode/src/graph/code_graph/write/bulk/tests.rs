use std::time::{Duration, Instant};

use gobby_core::falkor::suspension::SnapshotWaitDeferred;

use super::super::deletion::{cleanup_orphans_queries, clear_project_queries};
use super::{
    BatchExecutor, BatchGate, BatchOutcome, MIN_BATCH, REL_BATCH, execute_all_batched,
    execute_batched,
};
use crate::graph::typed_query::TypedQuery;

fn normalized(cypher: &str) -> String {
    cypher.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Answers each batch from `answer(limit)` and records the `$limit` every batch was sent with.
struct FakeExecutor<F: FnMut(i64) -> anyhow::Result<u64>> {
    answer: F,
    limits: Vec<i64>,
}

impl<F: FnMut(i64) -> anyhow::Result<u64>> FakeExecutor<F> {
    fn new(answer: F) -> Self {
        Self {
            answer,
            limits: Vec::new(),
        }
    }
}

impl<F: FnMut(i64) -> anyhow::Result<u64>> BatchExecutor for FakeExecutor<F> {
    fn run_batch(&mut self, query: &TypedQuery) -> anyhow::Result<u64> {
        let limit = query
            .params
            .get("limit")
            .and_then(|raw| raw.parse::<i64>().ok())
            .ok_or_else(|| anyhow::anyhow!("batch sent without an integer $limit"))?;
        self.limits.push(limit);
        (self.answer)(limit)
    }
}

/// Records the deadline of every `ensure`; fails every call with `failure` when set, and from
/// call number `defer_from` (counting from 1) on reports a `BGSAVE` wait that reached the deadline.
#[derive(Default)]
struct FakeGate {
    deadlines: Vec<Option<Instant>>,
    failure: Option<&'static str>,
    defer_from: Option<usize>,
}

impl BatchGate for FakeGate {
    fn ensure(&mut self, deadline: Option<Instant>) -> anyhow::Result<()> {
        self.deadlines.push(deadline);
        if self
            .defer_from
            .is_some_and(|from| self.deadlines.len() >= from)
        {
            return Err(anyhow::Error::new(SnapshotWaitDeferred {
                waited: Duration::from_millis(20),
            }));
        }
        match self.failure {
            Some(message) => anyhow::bail!(message),
            None => Ok(()),
        }
    }
}

fn delete_query() -> TypedQuery {
    TypedQuery::new(
        "MATCH (:CodeSymbol {project:$project})-[r]->() WITH r LIMIT $limit DELETE r RETURN count(*) AS deleted",
    )
}

#[test]
fn clear_queries_label_anchored_and_limited() {
    let queries = clear_project_queries("project-1").expect("clear queries");
    let cyphers = queries
        .iter()
        .map(|query| normalized(&query.cypher))
        .collect::<Vec<_>>();
    assert_eq!(
        cyphers.len(),
        9,
        "four relationship deletes then five node deletes, got {cyphers:#?}"
    );
    let relationship_labels = [
        "CodeSymbol",
        "CodeFile",
        "ExternalSymbol",
        "UnresolvedCallee",
    ];
    for (cypher, label) in cyphers.iter().zip(relationship_labels) {
        assert_eq!(
            cypher,
            &format!(
                "MATCH (:{label} {{project:$project}})-[r]->() WITH r LIMIT $limit DELETE r RETURN count(*) AS deleted"
            ),
            "relationship batches come first, anchored on the {label} label"
        );
    }
    let node_labels = cyphers[4..]
        .iter()
        .map(|cypher| {
            let label = cypher
                .strip_prefix("MATCH (n:")
                .and_then(|rest| rest.split_once(' '))
                .map(|(label, _)| label.to_string())
                .unwrap_or_default();
            assert_eq!(
                cypher,
                &format!(
                    "MATCH (n:{label} {{project:$project}}) WITH n LIMIT $limit DETACH DELETE n RETURN count(*) AS deleted"
                ),
                "node batches are label-anchored and limited"
            );
            label
        })
        .collect::<Vec<_>>();
    assert_eq!(
        node_labels.first().map(String::as_str),
        Some("CodeSymbol"),
        "symbols, the largest label, are deleted first"
    );
    let mut sorted = node_labels.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        [
            "CodeFile",
            "CodeModule",
            "CodeSymbol",
            "ExternalSymbol",
            "UnresolvedCallee"
        ],
        "every project label is cleared exactly once"
    );
    for query in &queries {
        assert_eq!(
            query.params.get("project").map(String::as_str),
            Some("'project-1'")
        );
        assert!(
            !query.params.contains_key("limit"),
            "the batch loop binds $limit, not the query builder"
        );
    }
}

#[test]
fn orphan_queries_limited() {
    let queries = cleanup_orphans_queries("project-1").expect("orphan queries");
    assert_eq!(queries.len(), 3);
    for (query, var) in queries.iter().zip(["m", "n", "s"]) {
        let cypher = normalized(&query.cypher);
        assert!(
            cypher.ends_with(&format!(
                "WITH {var} LIMIT $limit DETACH DELETE {var} RETURN count(*) AS deleted"
            )),
            "every orphan sweep deletes in limited batches and reports its count: {cypher}"
        );
        assert_eq!(
            cypher.matches("DETACH DELETE").count(),
            1,
            "no unlimited delete remains: {cypher}"
        );
    }
}

#[test]
fn repeats_until_a_short_batch() {
    let mut answers = [5_000_u64, 5_000, 1_200].into_iter();
    let mut executor = FakeExecutor::new(|_| Ok(answers.next().unwrap_or(0)));
    let mut gate = FakeGate::default();
    let outcome = execute_batched(&mut executor, &mut gate, delete_query(), REL_BATCH, None);
    assert_eq!(
        executor.limits,
        vec![REL_BATCH, REL_BATCH, REL_BATCH],
        "full batches repeat at the same limit until one comes back short"
    );
    assert_eq!(
        gate.deadlines,
        vec![None, None, None],
        "the gate is re-asserted before every batch"
    );
    assert_eq!(
        outcome.ok(),
        Some(BatchOutcome::Done(11_200)),
        "the outcome sums every batch's deleted count"
    );
}

#[test]
fn halves_on_server_timeout() {
    let mut first_answer = true;
    let mut executor = FakeExecutor::new(move |limit| {
        if limit > 1_250 {
            anyhow::bail!("Query timed out")
        }
        let deleted = if first_answer { 1_250 } else { 300 };
        first_answer = false;
        Ok(deleted)
    });
    let mut gate = FakeGate::default();
    let outcome = execute_batched(&mut executor, &mut gate, delete_query(), REL_BATCH, None);
    assert_eq!(
        executor.limits,
        vec![5_000, 2_500, 1_250, 1_250],
        "a server timeout (rolled back) halves the limit, and later batches keep the smaller limit"
    );
    assert_eq!(
        gate.deadlines.len(),
        4,
        "every attempt, retries included, is gated"
    );
    assert_eq!(outcome.ok(), Some(BatchOutcome::Done(1_550)));

    // A store that times out at every size stops at the floor with the timeout error.
    let mut always_times_out = FakeExecutor::new(|_| anyhow::bail!("Query timed out"));
    let outcome = execute_batched(
        &mut always_times_out,
        &mut FakeGate::default(),
        delete_query(),
        REL_BATCH,
        None,
    );
    assert_eq!(
        always_times_out.limits,
        vec![5_000, 2_500, 1_250, 625, 312, 156, MIN_BATCH],
        "halving floors at MIN_BATCH and does not retry below it"
    );
    let message = outcome.err().map(|error| format!("{error:#}"));
    assert!(
        message
            .as_deref()
            .is_some_and(|text| text.contains("Query timed out")),
        "a timeout at the floor is returned, got {message:?}"
    );
}

#[test]
fn stops_at_deadline() {
    // Always a full batch, so only the deadline can end the loop (capped so a broken loop ends).
    let mut calls = 0;
    let mut executor = FakeExecutor::new(move |limit| {
        calls += 1;
        Ok(if calls > 100 {
            0
        } else {
            u64::try_from(limit)?
        })
    });
    let mut gate = FakeGate::default();
    let deadline = Instant::now();
    let outcome = execute_batched(
        &mut executor,
        &mut gate,
        delete_query(),
        REL_BATCH,
        Some(deadline),
    );
    assert_eq!(
        executor.limits,
        vec![REL_BATCH],
        "one batch always runs, then a passed deadline stops the loop"
    );
    assert_eq!(
        gate.deadlines,
        vec![Some(deadline)],
        "the gate gets the deadline"
    );
    assert_eq!(
        outcome.ok(),
        Some(BatchOutcome::Deferred(5_000)),
        "rows left at the deadline defer with the count deleted so far"
    );
}

#[test]
fn server_timeout_past_deadline_defers_instead_of_retrying() {
    let mut executor = FakeExecutor::new(|_| anyhow::bail!("Query timed out"));
    let outcome = execute_batched(
        &mut executor,
        &mut FakeGate::default(),
        delete_query(),
        REL_BATCH,
        Some(Instant::now()),
    );
    assert_eq!(
        executor.limits,
        vec![REL_BATCH],
        "past the deadline a rolled-back batch is not retried at a smaller limit"
    );
    assert_eq!(
        outcome.ok(),
        Some(BatchOutcome::Deferred(0)),
        "the timed-out rows are left for a later run"
    );
}

#[test]
fn no_later_query_starts_past_deadline() {
    // Every batch comes back short, so each query is done after one batch.
    let mut executor = FakeExecutor::new(|_| Ok(7));
    let queries = [
        (delete_query(), REL_BATCH),
        (delete_query(), REL_BATCH),
        (delete_query(), REL_BATCH),
    ];
    let outcome = execute_all_batched(
        &mut executor,
        &mut FakeGate::default(),
        queries.clone(),
        Some(Instant::now()),
    );
    assert_eq!(
        executor.limits,
        vec![REL_BATCH],
        "the first query runs its batch; the later ones wait for a run with budget left"
    );
    assert_eq!(outcome.ok(), Some(BatchOutcome::Deferred(7)));

    let mut executor = FakeExecutor::new(|_| Ok(7));
    let outcome = execute_all_batched(&mut executor, &mut FakeGate::default(), queries, None);
    assert_eq!(
        executor.limits.len(),
        3,
        "with no deadline every query runs"
    );
    assert_eq!(outcome.ok(), Some(BatchOutcome::Done(21)));
}

#[test]
fn deferral_without_a_deadline_is_an_error() {
    assert_eq!(BatchOutcome::Done(4).require_done().ok(), Some(4));
    let message = BatchOutcome::Deferred(4)
        .require_done()
        .err()
        .map(|error| format!("{error:#}"));
    assert!(
        message
            .as_deref()
            .is_some_and(|text| text.contains("rows left")),
        "a partial delete never reads as a finished one, got {message:?}"
    );
}

#[test]
fn other_errors_are_not_retried() {
    let mut executor = FakeExecutor::new(|_| anyhow::bail!("connection reset by peer"));
    let outcome = execute_batched(
        &mut executor,
        &mut FakeGate::default(),
        delete_query(),
        REL_BATCH,
        None,
    );
    assert_eq!(
        executor.limits,
        vec![REL_BATCH],
        "only a server timeout is retried"
    );
    let message = outcome.err().map(|error| format!("{error:#}"));
    assert!(
        message
            .as_deref()
            .is_some_and(|text| text.contains("connection reset by peer")),
        "the error is returned as it is, got {message:?}"
    );
}

#[test]
fn gate_failure_stops_before_the_batch() {
    let mut executor = FakeExecutor::new(|_| Ok(0));
    let mut gate = FakeGate {
        failure: Some("a FalkorDB BGSAVE was still in progress"),
        ..FakeGate::default()
    };
    let outcome = execute_batched(&mut executor, &mut gate, delete_query(), REL_BATCH, None);
    assert_eq!(
        gate.deadlines.len(),
        1,
        "the gate is asked before the batch"
    );
    assert!(
        executor.limits.is_empty(),
        "no batch runs while the gate refuses"
    );
    let message = outcome.err().map(|error| format!("{error:#}"));
    assert!(
        message
            .as_deref()
            .is_some_and(|text| text.contains("BGSAVE was still in progress")),
        "the gate's error is returned, got {message:?}"
    );
}

#[test]
fn bgsave_wait_at_the_deadline_defers_the_batches() {
    let mut executor = FakeExecutor::new(|limit| Ok(u64::try_from(limit)?));
    let mut gate = FakeGate {
        defer_from: Some(2),
        ..FakeGate::default()
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    let outcome = execute_batched(
        &mut executor,
        &mut gate,
        delete_query(),
        REL_BATCH,
        Some(deadline),
    );
    assert_eq!(
        executor.limits,
        vec![REL_BATCH],
        "no batch runs once the gate's BGSAVE wait reached the deadline"
    );
    assert_eq!(
        outcome.as_ref().ok(),
        Some(&BatchOutcome::Deferred(5_000)),
        "a BGSAVE wait that reaches the deadline defers with the count deleted so far, got \
         {outcome:?}"
    );
}

/// Live checks against the isolated store only (`gobby_test_support::falkor_store`); skipped when
/// `GOBBY_TEST_FALKOR_PASSWORD` is unset. Each test uses a uniquely named graph it deletes.
mod falkor_store {
    use std::time::{Duration, Instant};

    use super::super::super::CodeGraph;
    use super::super::{BatchGate, BatchOutcome};
    use gobby_core::falkor::GraphClient;

    /// Drops the uniquely named graph when the test ends, assertion failures included.
    struct LiveGraph(GraphClient);

    impl Drop for LiveGraph {
        fn drop(&mut self) {
            if let Err(error) = self.0.delete_graph() {
                eprintln!("could not delete the live bulk-clear test graph: {error:#}");
            }
        }
    }

    /// Records when each batch was gated; never touches the store's save schedule.
    #[derive(Default)]
    struct TimingGate {
        at: Vec<Instant>,
    }

    impl BatchGate for TimingGate {
        fn ensure(&mut self, _deadline: Option<Instant>) -> anyhow::Result<()> {
            self.at.push(Instant::now());
            Ok(())
        }
    }

    fn count(client: &mut GraphClient, cypher: &str, project: &str) -> anyhow::Result<i64> {
        let params =
            std::collections::HashMap::from([("project".to_string(), format!("'{project}'"))]);
        let rows = client.query(cypher, Some(params))?;
        Ok(rows
            .first()
            .and_then(|row| row.get("c"))
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(-1))
    }

    fn nodes(client: &mut GraphClient, project: &str) -> anyhow::Result<i64> {
        count(
            client,
            "MATCH (n {project: $project}) RETURN count(n) AS c",
            project,
        )
    }

    fn edges(client: &mut GraphClient, project: &str) -> anyhow::Result<i64> {
        count(
            client,
            "MATCH (n {project: $project})-[r]->() RETURN count(r) AS c",
            project,
        )
    }

    /// One project: a file defining `symbols` symbols that each call the project's hub callee
    /// `calls_per_symbol` times, an imported module, and one external callee.
    fn seed(
        client: &mut GraphClient,
        project: &str,
        symbols: i64,
        calls_per_symbol: i64,
    ) -> anyhow::Result<()> {
        let statements = [
            format!(
                "CREATE (:CodeFile {{project: '{project}', path: 'src/hub.rs'}}),
                        (:UnresolvedCallee {{project: '{project}', id: 'hub'}}),
                        (:ExternalSymbol {{project: '{project}', id: 'ext'}}),
                        (:CodeModule {{project: '{project}', name: 'std'}})"
            ),
            format!(
                "MATCH (f:CodeFile {{project: '{project}', path: 'src/hub.rs'}}),
                       (m:CodeModule {{project: '{project}', name: 'std'}})
                 CREATE (f)-[:IMPORTS {{content_hash: 'h1'}}]->(m)"
            ),
            format!(
                "MATCH (f:CodeFile {{project: '{project}', path: 'src/hub.rs'}}),
                       (h:UnresolvedCallee {{project: '{project}', id: 'hub'}}),
                       (e:ExternalSymbol {{project: '{project}', id: 'ext'}})
                 UNWIND range(0, {last}) AS i
                 CREATE (f)-[:DEFINES {{content_hash: 'h1'}}]->(s:CodeSymbol {{
                     project: '{project}', id: 's' + toString(i), file_path: 'src/hub.rs'}})
                 CREATE (s)-[:CALLS {{line: 0, content_hash: 'h1'}}]->(e)
                 WITH s, h
                 UNWIND range(1, {calls_per_symbol}) AS j
                 CREATE (s)-[:CALLS {{line: j, content_hash: 'h1'}}]->(h)",
                last = symbols - 1
            ),
        ];
        for statement in statements {
            client.query(&statement, None)?;
        }
        Ok(())
    }

    /// A hub callee with 20,000 incoming CALLS is cleared in bounded batches, and two other
    /// projects that share its labels and ids are left exactly as they were.
    #[test]
    fn clear_bounded_with_hub_callee() -> anyhow::Result<()> {
        let Some(store) = gobby_test_support::falkor_store::isolated_falkor()? else {
            return Ok(());
        };
        let config = gobby_core::config::FalkorConfig {
            host: store.host,
            port: store.port,
            password: Some(store.password),
        };
        let graph_name = gobby_test_support::falkor_store::unique_graph_name("gcode_bulk_clear");
        let mut live = LiveGraph(GraphClient::from_config(&config, &graph_name)?);
        let client = &mut live.0;
        CodeGraph::new("p-hub", client).ensure_project_indexes()?;
        seed(client, "p-hub", 2_000, 10)?;
        seed(client, "p-left", 40, 5)?;
        seed(client, "p-right", 25, 3)?;
        let hub_nodes = nodes(client, "p-hub")?;
        let hub_edges = edges(client, "p-hub")?;
        assert_eq!(
            count(
                client,
                "MATCH ()-[r:CALLS]->(:UnresolvedCallee {project: $project, id: 'hub'}) RETURN count(r) AS c",
                "p-hub"
            )?,
            20_000,
            "the fixture's hub callee has 20,000 incoming CALLS"
        );
        let before = [
            (nodes(client, "p-left")?, edges(client, "p-left")?),
            (nodes(client, "p-right")?, edges(client, "p-right")?),
        ];

        let mut gate = TimingGate::default();
        let outcome = CodeGraph::new("p-hub", client).clear_project_in_batches(&mut gate, None)?;
        // The clear's return ends its final batch, which no later gate call would time.
        gate.at.push(Instant::now());

        assert_eq!(
            nodes(client, "p-hub")?,
            0,
            "the cleared project has no nodes left"
        );
        let deleted = u64::try_from(hub_nodes + hub_edges)?;
        assert_eq!(
            outcome,
            BatchOutcome::Done(deleted),
            "the outcome counts every deleted relationship and node"
        );
        assert!(
            gate.at.len() > 12,
            "the 20,000 hub CALLS take at least four batches, then one per other query: {} batches",
            gate.at.len() - 1
        );
        let slowest = gate
            .at
            .windows(2)
            .map(|pair| pair[1].duration_since(pair[0]))
            .max()
            .unwrap_or_default();
        assert!(
            slowest < Duration::from_secs(10),
            "every 5,000-row batch, the final one included, finishes well inside the 29 s client \
             timeout, slowest {slowest:?}"
        );
        assert_eq!(
            [
                (nodes(client, "p-left")?, edges(client, "p-left")?),
                (nodes(client, "p-right")?, edges(client, "p-right")?),
            ],
            before,
            "the other projects keep every node and relationship"
        );
        Ok(())
    }
}
