//! A Python segment's `skip_rest` ends the Python half of the iteration: later Python segments
//! are dropped, and a later native step runs only when its error scope is one no Python step of
//! the group shares (R41, R42d, R43, R45, R49), while a native scope failure keeps skipping only
//! its own scope (R17).

use crate::periodic::registry::AttemptContext;
use gobby_core::family::ConfigEpoch;

use super::*;

/// The first iteration of `name`, planned as a Python segment that fails with `skip_rest` after
/// 4 s, then each of `natives` bound as a native segment with its error scope, then a closing
/// Python segment. Returns the worker, the iteration's result and the driver's start instant.
async fn skip_rest_iteration(
    name: &str,
    natives: &[(&ProbeNative, &str)],
    capture: bool,
    iteration_timeout: Option<Duration>,
) -> (FakeWorker, Option<LastResult>, Instant) {
    let mut segments = vec![python("first")];
    segments.extend(
        natives
            .iter()
            .map(|(probe, scope)| native_in(probe.step, false, scope)),
    );
    segments.push(python("closing"));
    let registry = Registry::new(vec![GroupSpec {
        iteration_timeout,
        ..group(name, segments)
    }]);
    let registry = Arc::new(if capture {
        registry.with_attempt_capture(|| AttemptContext {
            epoch: ConfigEpoch::unpublished(),
            utc_anchor: std::time::UNIX_EPOCH,
        })
    } else {
        registry
    });
    for (probe, _) in natives {
        let bound = registry.bind_native(probe.step, Arc::new((*probe).clone()));
        assert_eq!(bound, Ok(()), "binding before start is accepted");
    }
    let kinds: Vec<String> = std::iter::once("python".to_owned())
        .chain(
            natives
                .iter()
                .map(|(probe, _)| format!("native:{}", probe.step)),
        )
        .chain(std::iter::once("python".to_owned()))
        .collect();
    let kinds: Vec<&str> = kinds.iter().map(String::as_str).collect();
    let worker = FakeWorker::scheduling(&[(name, 0, &kinds)]);
    worker.script(
        name,
        0,
        SegScript {
            elapsed: 4 * SECOND,
            ok: false,
            skip_rest: true,
            ..SegScript::default()
        },
    );
    let handle = driver(&registry);
    let origin = Instant::now();
    attach(&handle, GENERATION, &worker);
    sleep(30 * SECOND).await;
    let result = last_result(&registry, name);
    (worker, result, origin)
}

/// The segment numbers of `group`'s Python starts.
fn python_starts(worker: &FakeWorker, group: &str) -> Vec<Option<u32>> {
    worker
        .starts(group)
        .into_iter()
        .map(|frame| frame.segment)
        .collect()
}

#[tokio::test(start_paused = true)]
async fn r41_skip_rest_runs_an_own_scope_native_and_drops_later_python() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let own = ProbeNative::new("own-step", SECOND);
    let (worker, result, _) = skip_rest_iteration("alpha", &[(&own, "own")], true, None).await;

    assert_eq!(
        own.run_count(),
        1,
        "a native whose scope no Python step shares outlasts the Python skip_rest"
    );
    assert_eq!(
        python_starts(&worker, "alpha"),
        [Some(0)],
        "the closing Python segment is dropped: no start is sent for it"
    );
    assert_eq!(
        result.map(|result| (result.ok, result.skipped_rest, result.error)),
        Some((false, true, Some("segment failed".to_owned()))),
        "the iteration failed, keeps the first error and reports the rest skipped"
    );
}

#[tokio::test(start_paused = true)]
async fn r42d_skip_rest_without_an_attempt_capture_still_runs_the_own_scope_native() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    // No attempt capture is installed, so the attempt carries no context; the skip decision
    // depends only on the static scopes.
    let own = ProbeNative::new("own-step", SECOND);
    let (worker, result, _) = skip_rest_iteration("alpha", &[(&own, "own")], false, None).await;

    assert_eq!(
        own.run_count(),
        1,
        "the own-scope native runs without a capture"
    );
    assert_eq!(python_starts(&worker, "alpha"), [Some(0)]);
    assert_eq!(
        result.map(|result| (result.ok, result.skipped_rest, result.error)),
        Some((false, true, Some("segment failed".to_owned())))
    );
}

#[tokio::test(start_paused = true)]
async fn r43_skip_rest_skips_a_native_whose_scope_is_its_python_rule() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    // A synthetic group's Python rule is (false, "pass"), so a native in scope "pass" stands in
    // for a Python step and is skipped, while the own-scope native after it still runs.
    let shared = ProbeNative::new("shared-step", SECOND);
    let own = ProbeNative::new("own-step", SECOND);
    let (worker, result, _) =
        skip_rest_iteration("alpha", &[(&shared, "pass"), (&own, "own")], true, None).await;

    assert_eq!(
        shared.run_count(),
        0,
        "a native whose scope equals its Python rule's is skipped"
    );
    assert_eq!(own.run_count(), 1, "the own-scope native still runs");
    assert_eq!(python_starts(&worker, "alpha"), [Some(0)]);
    assert_eq!(
        result.map(|result| (result.ok, result.skipped_rest)),
        Some((false, true))
    );
}

#[tokio::test(start_paused = true)]
async fn r45_agent_monitor_skip_rest_skips_a_native_sharing_a_python_step_scope() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    // In the agent-monitor rules a named Python step has scope "resume-callback", which is not
    // the group default, so this native is skipped by the group's rule list, not its own rule.
    const GROUP: &str = "agent-monitor";
    let resume = ProbeNative::new("resume-probe", SECOND);
    let own = ProbeNative::new("own-probe", SECOND);
    assert_ne!(
        steps::python_rule(GROUP, resume.step).1,
        "resume-callback",
        "precondition: the native's own Python rule has another scope"
    );
    let (worker, result, _) = skip_rest_iteration(
        GROUP,
        &[(&resume, "resume-callback"), (&own, "own")],
        true,
        None,
    )
    .await;

    assert_eq!(
        resume.run_count(),
        0,
        "a native sharing the scope of a Python step of its group is skipped"
    );
    assert_eq!(own.run_count(), 1, "the own-scope native still runs");
    assert_eq!(python_starts(&worker, GROUP), [Some(0)]);
    assert_eq!(
        result.map(|result| (result.ok, result.skipped_rest)),
        Some((false, true))
    );
}

#[tokio::test(start_paused = true)]
async fn r49_an_own_scope_native_past_the_deadline_times_out_and_ends_the_iteration() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let slow = ProbeNative::new("slow-own", 60 * SECOND);
    let after = ProbeNative::new("after-own", SECOND);
    let (worker, result, origin) = skip_rest_iteration(
        "alpha",
        &[(&slow, "own"), (&after, "own-2")],
        true,
        Some(10 * SECOND),
    )
    .await;

    let dropped: Vec<Duration> = slow.dropped().iter().map(|at| *at - origin).collect();
    assert_eq!(
        dropped,
        [10 * SECOND],
        "the own-scope native runs after the skip_rest and is cut at the 10 s deadline"
    );
    assert_eq!(after.run_count(), 0, "nothing runs after the timeout");
    assert_eq!(python_starts(&worker, "alpha"), [Some(0)]);
    assert_eq!(
        result.map(|result| (
            result.ok,
            result.timed_out,
            result.skipped_rest,
            result.error
        )),
        Some((false, true, true, Some("segment failed".to_owned()))),
        "the iteration timed out, skipped the rest and keeps the Python segment's first error"
    );
}

#[tokio::test(start_paused = true)]
async fn r17_a_native_scope_failure_skips_its_scope_and_an_own_scope_native_still_runs() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let failing = ProbeNative {
        ok: false,
        ..ProbeNative::new("pass-fail", SECOND)
    };
    let same_scope = ProbeNative::new("pass-later", SECOND);
    let own = ProbeNative::new("own-later", SECOND);
    let registry = Arc::new(Registry::new(vec![group(
        "alpha",
        vec![
            python("first"),
            native_in("pass-fail", true, "monitor-pass"),
            native_in("pass-later", true, "monitor-pass"),
            native_in("own-later", true, "own"),
        ],
    )]));
    for probe in [&failing, &same_scope, &own] {
        let bound = registry.bind_native(probe.step, Arc::new(probe.clone()));
        assert_eq!(bound, Ok(()), "binding before start is accepted");
    }
    let worker = FakeWorker::scheduling(&[(
        "alpha",
        0,
        &[
            "python",
            "native:pass-fail",
            "native:pass-later",
            "native:own-later",
        ],
    )]);
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(20 * SECOND).await;

    assert_eq!(failing.run_count(), 1, "the failing native ran");
    assert_eq!(
        same_scope.run_count(),
        0,
        "the later native of the failed scope is skipped"
    );
    assert_eq!(own.run_count(), 1, "a native of another scope still runs");
    assert_eq!(
        last_result(&registry, "alpha").map(|result| (
            result.ok,
            result.skipped_rest,
            result.error
        )),
        Some((false, false, Some("pass-fail failed".to_owned()))),
        "the iteration failed and ran to its end"
    );
}
