//! Native replay of the session terminal send_keys acceptance cases.
use super::*;

pub(super) const IDLE: &str = "────────────────────\n❯ \n────────────────────";
pub(super) const SPINNER: &str = "Stop hook error: validation failed\n✻ Thinking… (12s · esc to interrupt)\n────────────────────\n❯ \n────────────────────";
pub(super) const UNCONFIRMED: &str = "send_keys_target_unconfirmed";
const SHELL: &str = "send_keys_target_bare_shell";
pub(super) const BUSY: &str = "send_keys_composer_not_idle";
pub(super) const CREDENTIAL: &str = "send_keys_credential_prompt";
const NO_PANE: &str = "send_keys_no_live_terminal";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Composer {
    Empty,
    Draft,
    Held,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Foreground {
    Provider,
    MissingGroup,
    Unreadable,
    Shell,
    Other(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pane {
    Missing,
    Unreadable,
    Frame(&'static str),
}

#[derive(Clone, Copy)]
pub(super) struct Case {
    pub(super) id: &'static str,
    code: &'static str,
    pub(super) foreground: Foreground,
    pub(super) composer: Composer,
    pub(super) pane: Pane,
}

pub(super) const BASE: Case = Case {
    id: "idle",
    code: "",
    foreground: Foreground::Provider,
    composer: Composer::Empty,
    pane: Pane::Frame(IDLE),
};

pub(super) const fn frame(id: &'static str, code: &'static str, text: &'static str) -> Case {
    Case {
        id,
        code,
        pane: Pane::Frame(text),
        ..BASE
    }
}

pub(super) const fn composer(id: &'static str, state: Composer) -> Case {
    Case {
        id,
        code: BUSY,
        composer: state,
        ..BASE
    }
}

pub(super) const fn foreground(id: &'static str, code: &'static str, process: Foreground) -> Case {
    Case {
        id,
        code,
        foreground: process,
        ..BASE
    }
}

const REFUSALS: [Case; 27] = [
    Case {
        id: "no-live-terminal",
        code: NO_PANE,
        ..BASE
    },
    foreground("missing-pgid", UNCONFIRMED, Foreground::MissingGroup),
    foreground("foreground-unread", UNCONFIRMED, Foreground::Unreadable),
    foreground("bare-shell", SHELL, Foreground::Shell),
    composer("human-draft", Composer::Draft),
    composer("daemon-held-text", Composer::Held),
    composer("untracked", Composer::Unknown),
    Case {
        id: "pane-missing",
        code: UNCONFIRMED,
        pane: Pane::Missing,
        ..BASE
    },
    Case {
        id: "snapshot-unread",
        code: UNCONFIRMED,
        pane: Pane::Unreadable,
        ..BASE
    },
    frame("empty-pane", UNCONFIRMED, ""),
    frame("blank-pane", UNCONFIRMED, " \n\t"),
    foreground(
        "non-agent-foreground",
        UNCONFIRMED,
        Foreground::Other("vim"),
    ),
    foreground(
        "exited-cli-stale-composer",
        UNCONFIRMED,
        Foreground::Other("python"),
    ),
    frame("password", CREDENTIAL, "Password:"),
    frame("sudo", CREDENTIAL, "[sudo] password for josh:"),
    frame(
        "passphrase",
        CREDENTIAL,
        "Enter passphrase for key '/home/josh/.ssh/id':",
    ),
    frame("api-key", CREDENTIAL, "Enter API key:"),
    frame("busy-cli-no-composer", BUSY, "Thinking..."),
    frame(
        "stale-composer-live-turn",
        BUSY,
        "────────────────────\n❯ \n────────────────────\nRunning tests... esc to interrupt",
    ),
    frame(
        "stale-composer-active-work",
        BUSY,
        "────────────────────\n❯ \n────────────────────\nRunning tests...",
    ),
    frame(
        "stale-composer-turn-in-flight",
        BUSY,
        "────────────────────\n❯ \n────────────────────\nesc to interrupt",
    ),
    frame(
        "stop-hook-over-live-turn",
        BUSY,
        "Stop hook error: validation failed\n────────────────────\n❯ \n────────────────────\nesc to interrupt",
    ),
    frame(
        "stop-hook-over-active-work",
        BUSY,
        "Stop hook error: validation failed\n────────────────────\n❯ \n────────────────────\nRunning tests...",
    ),
    frame(
        "gobby-rule-over-live-turn",
        BUSY,
        "Rule enforced by Gobby: validation required\n────────────────────\n❯ \n────────────────────\nesc to interrupt",
    ),
    frame(
        "gobby-rule-over-active-work",
        BUSY,
        "Rule enforced by Gobby: validation required\n────────────────────\n❯ \n────────────────────\nRunning tests...",
    ),
    frame("hook-denial-over-spinner-above-frame", BUSY, SPINNER),
    Case {
        id: "lookup-raises",
        code: UNCONFIRMED,
        ..BASE
    },
];

impl Case {
    pub(super) fn expected(self, idle_gate: bool) -> Expected {
        let code = if !idle_gate && self.code == BUSY {
            ""
        } else {
            self.code
        };
        let foreground = !matches!(self.id, "no-live-terminal" | "lookup-raises")
            && self.foreground != Foreground::MissingGroup;
        let frame = foreground
            && self.foreground == Foreground::Provider
            && !(idle_gate && self.composer != Composer::Empty)
            && self.pane != Pane::Missing;
        let recovery = if code == BUSY {
            match self.composer {
                Composer::Held => Some("send_keys(keys='ctrl_u', literal=false)"),
                Composer::Draft | Composer::Unknown => Some("gobby-sessions:release_composer"),
                Composer::Empty => None,
            }
        } else {
            None
        };
        Expected {
            code,
            foreground: usize::from(foreground),
            frames: usize::from(frame),
            recovery,
            ..Expected::default()
        }
    }
}

#[test]
fn gate_refusals() {
    let outcome = replay(REFUSALS, true);
    assert!(outcome.is_ok(), "{outcome:?}");
}

#[test]
fn gate_without_idle_check() {
    let outcome = replay(REFUSALS, false);
    assert!(outcome.is_ok(), "{outcome:?}");
}

#[test]
fn gate_idle_and_credential_position() {
    let outcome = replay(
        [
            BASE,
            frame(
                "password-above-frame",
                "",
                "Password:\n────────────────────\n❯ \n────────────────────",
            ),
            frame("ansi-password", CREDENTIAL, "\x1b[31mPassword:\x1b[0m\n \n"),
            frame(
                "visible-draft",
                BUSY,
                "────────────────────\n❯ unfinished\n────────────────────",
            ),
        ],
        true,
    );
    assert!(outcome.is_ok(), "{outcome:?}");
}

#[test]
fn gate_activity_error() {
    let outcome = replay(
        [frame(
            "busy-rule-issue",
            BUSY,
            concat!(
                "Stop hook error: validation failed\n",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "! ready\n────────────────────\n❯ \n────────────────────",
            ),
        )],
        true,
    );
    assert!(outcome.is_ok(), "{outcome:?}");
}

#[test]
fn gate_requires_an_installed_manifest_for_idle_checks() -> Result<()> {
    with_bound_terminal(|pool, context| async move {
        let case = Case {
            id: "missing-manifests",
            ..BASE
        };
        let idle = run(&pool, caller(context.clone()), RequestCase::new(case, true)).await?;
        let manual = run(&pool, caller(context), RequestCase::new(case, false)).await?;
        let checks = [
            idle.check(
                "idle/missing-manifests",
                Expected {
                    code: UNCONFIRMED,
                    foreground: 1,
                    ..Expected::default()
                },
            ),
            manual.check("manual/missing-manifests", BASE.expected(false)),
        ];
        let failures: Vec<_> = checks
            .into_iter()
            .filter_map(Result::err)
            .map(|err| err.to_string())
            .collect();
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    })
}

#[test]
fn public_gate_routes() -> Result<()> {
    with_bound_terminal(|pool, context| async move {
        let mut failures = Vec::new();
        let mut agent = caller(context.clone());
        agent.caller = Some(ToolCaller::Agent {
            session_id: CALLER.into(),
            project_id: PROJECT.into(),
            user_id: Some(USER.into()),
            agent_run_id: None,
        });
        for (id, actor) in [("capable", agent), ("operator", caller(context.clone()))] {
            let result = run(&pool, actor, RequestCase::new(BASE, false)).await?;
            if let Err(error) = result.check(id, BASE.expected(false)) {
                failures.push(error.to_string());
            }
            if result.counts.writes
                != [Step {
                    kind: Kind::Text,
                    payload: "resume".into(),
                    submit: true,
                }]
            {
                failures.push(format!("{id}: wrong write"));
            }
        }
        let shell = foreground("operator-bare-shell", SHELL, Foreground::Shell);
        let result = run(&pool, caller(context), RequestCase::new(shell, false)).await?;
        if let Err(error) = result.check(shell.id, shell.expected(false)) {
            failures.push(error.to_string());
        }
        if !result.answer["error"]
            .as_str()
            .is_some_and(|s| s.contains("gobby-agents:send_message"))
        {
            failures.push("operator-bare-shell: missing communication route".into());
        }
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    })
}

#[test]
fn gate_owner_selection() -> Result<()> {
    with_bound_terminal(|pool, context| async move {
        let mut failures = Vec::new();
        for id in ["owner", "no-route", "no-ledger", "stale-epoch"] {
            let mut request = RequestCase::new(BASE, false);
            request.no_route = id == "no-route";
            request.no_ledger = id == "no-ledger";
            request.stale_epoch = id == "stale-epoch";
            let expected = if id != "owner" {
                Expected {
                    code: UNCONFIRMED,
                    ..Expected::default()
                }
            } else {
                BASE.expected(false)
            };
            let outcome = run(&pool, caller(context.clone()), request).await?;
            if let Err(error) = outcome.check(id, expected) {
                failures.push(error.to_string());
            }
        }
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    })
}

#[test]
fn native_gate_requires_a_verified_caller_and_bound_subject() -> Result<()> {
    with_bound_terminal(|pool, context| async move {
        let mut failures = Vec::new();
        let mut wrong_sender = caller(context.clone());
        wrong_sender.session_id = Some(TARGET.into());
        let mut wrong_project = caller(context.clone());
        wrong_project.project_id = Some(OTHER_PROJECT.into());
        wrong_project.caller = Some(ToolCaller::Session {
            session_id: CALLER.into(),
            project_id: OTHER_PROJECT.into(),
            user_id: Some(USER.into()),
        });
        let mut wrong_user = caller(context.clone());
        wrong_user.caller = Some(ToolCaller::Session {
            session_id: CALLER.into(),
            project_id: PROJECT.into(),
            user_id: Some(OTHER_USER.into()),
        });
        for (id, actor) in [
            ("dispatch", wrong_sender),
            ("project", wrong_project),
            ("owner", wrong_user),
            ("api-key", context.clone()),
        ] {
            let mut request = RequestCase::new(composer(id, Composer::Held), false);
            request.keys = "ctrl_u";
            request.literal = false;
            request.drain = true;
            let result = run(&pool, actor, request).await?;
            if result.answer["success"] != false
                || !result.ops.is_empty()
                || result.counts != Counts::default()
                || !matches!(result.composer, ComposerRead::Held { .. })
            {
                failures.push(format!("{id}: unauthorized effect"));
            }
        }
        change(&pool, &format!("INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'Other'); UPDATE sessions SET project_id = '{OTHER_PROJECT}' WHERE id = '{TARGET}'")).await?;
        let result = run(
            &pool,
            caller(context.clone()),
            RequestCase::new(BASE, false),
        )
        .await?;
        if result.answer["success"] != false
            || !result.ops.is_empty()
            || result.counts != Counts::default()
        {
            failures.push("target/terminal project mismatch".into());
        }
        change(
            &pool,
            &format!("UPDATE terminals SET project_id = '{OTHER_PROJECT}' WHERE id = '{TERMINAL}'"),
        )
        .await?;
        let mut lookup = caller(context.clone());
        lookup.project_id = Some(OTHER_PROJECT.into());
        let mut request = RequestCase::new(BASE, false);
        request.reference = "terminal-recipient";
        let result = run(&pool, lookup, request).await?;
        if let Err(error) = result.check("cross-project", BASE.expected(false)) {
            failures.push(error.to_string());
        }
        change(&pool, &format!(
            "INSERT INTO machines (id, hostname, owner_user_id) VALUES ('{OTHER_MACHINE}', 'mismatch', '{USER}');
             UPDATE sessions SET machine_id = '{OTHER_MACHINE}' WHERE id = '{TARGET}'"
        )).await?;
        let result = run(&pool, caller(context), RequestCase::new(BASE, false)).await?;
        if result.answer["success"] != false
            || !result.ops.is_empty()
            || result.counts != Counts::default()
        {
            failures.push("target/terminal machine mismatch".into());
        }
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    })
}

#[test]
fn owner_api_key_wake_checks_ownership_before_recipient_policy() -> Result<()> {
    with_bound_terminal_dispatch(|pool, mut context, dispatch| async move {
        context.dispatch_authority = Some(dispatch.authority().clone());
        change(
            &pool,
            &format!(
                "INSERT INTO agent_definitions (id, project_id, name, enabled, definition_json, source)
                 VALUES
                    (gen_random_uuid(), '{PROJECT}', 'fixture-wake-sender', true,
                     '{{\"name\":\"fixture-wake-sender\",\"prompts\":{{\"agent\":\"Fixture\"}},
                        \"workflows\":{{\"rule_selectors\":{{\"include\":[]}}}}}}', 'custom'),
                    (gen_random_uuid(), '{PROJECT}', 'fixture-wake-recipient', true,
                     '{{\"name\":\"fixture-wake-recipient\",\"prompts\":{{\"agent\":\"Fixture\"}},
                        \"workflows\":{{\"rule_selectors\":{{\"include\":[]}}}},
                        \"message_sender_capabilities\":[\"fixture_wake\"]}}', 'custom');
                 INSERT INTO session_variables (session_id, variables) VALUES
                    ('{CALLER}', '{{\"_agent_type\":\"fixture-wake-sender\"}}'),
                    ('{TARGET}', '{{\"_agent_type\":\"fixture-wake-recipient\"}}')"
            ),
        )
        .await?;
        let withheld = run(&pool, context.clone(), RequestCase::new(BASE, true)).await?;
        withheld.check(
            "admitted-api-key-withheld-wake",
            Expected {
                code: "message_recipient_not_allowed",
                ..Expected::default()
            },
        )?;

        change(
            &pool,
            &format!("UPDATE sessions SET status = 'stopped' WHERE id = '{CALLER}'"),
        )
        .await?;
        let unconfirmed = run(&pool, context, RequestCase::new(BASE, true)).await?;
        unconfirmed.check(
            "unadmitted-api-key-withheld-wake",
            Expected {
                code: "send_keys_target_unconfirmed",
                ..Expected::default()
            },
        )?;
        drop(dispatch);
        Ok(())
    })
}

async fn queued_messages(pool: &Pool) -> Result<i64> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM inter_session_messages
             WHERE to_session = $1::text::uuid AND delivered_at IS NULL",
            &[&TARGET],
        )
        .await?
        .get(0))
}

/// The whole native wake with no Python worker: admission, gate, ledger, route and coordinator
/// are the real ones. The terminal host is a double, so no gterm process receives the text.
#[test]
fn workerless_wake_writes_its_fixed_line_once() -> Result<()> {
    with_bound_terminal(|pool, context| async move {
        change(
            &pool,
            &format!(
                "INSERT INTO agent_definitions (id, project_id, name, enabled, definition_json, source)
                 VALUES
                    (gen_random_uuid(), '{PROJECT}', 'fixture-wake-sender', true,
                     '{{\"name\":\"fixture-wake-sender\",\"prompts\":{{\"agent\":\"Fixture\"}},
                        \"workflows\":{{\"rule_selectors\":{{\"include\":[]}}}},
                        \"capabilities\":[]}}', 'custom'),
                    (gen_random_uuid(), '{PROJECT}', 'fixture-wake-recipient', true,
                     '{{\"name\":\"fixture-wake-recipient\",\"prompts\":{{\"agent\":\"Fixture\"}},
                        \"workflows\":{{\"rule_selectors\":{{\"include\":[]}}}},
                        \"message_sender_capabilities\":[\"fixture_wake\"]}}', 'custom');
                 INSERT INTO session_variables (session_id, variables) VALUES
                    ('{CALLER}', '{{\"_agent_type\":\"fixture-wake-sender\"}}'),
                    ('{TARGET}', '{{\"_agent_type\":\"fixture-wake-recipient\"}}');
                 INSERT INTO inter_session_messages (id, from_session, to_session, content, sent_at)
                 VALUES (gen_random_uuid(), '{CALLER}', '{TARGET}', 'Pending fixture message', now())"
            ),
        )
        .await?;
        let workerless = || {
            let mut request = RequestCase::new(BASE, true);
            request.no_worker = true;
            request
        };

        let withheld = run(&pool, caller(context.clone()), workerless()).await?;
        withheld.check(
            "workerless-wake-without-the-capability",
            Expected {
                code: "message_recipient_not_allowed",
                ..Expected::default()
            },
        )?;

        change(
            &pool,
            "UPDATE agent_definitions
             SET definition_json = jsonb_set(definition_json, '{capabilities}', '[\"fixture_wake\"]')
             WHERE name = 'fixture-wake-sender'",
        )
        .await?;
        let delivered = run(&pool, caller(context), workerless()).await?;
        delivered.check("workerless-wake", BASE.expected(true))?;
        assert_eq!(
            delivered.counts.writes,
            [Step {
                kind: Kind::Text,
                payload: "continue: check your queued Gobby messages and proceed".into(),
                submit: true,
            }]
        );
        assert_eq!(delivered.composer, ComposerRead::Empty);
        assert_eq!(
            queued_messages(&pool).await?,
            1,
            "send_wake must leave the message queued"
        );
        Ok(())
    })
}

#[test]
fn owner_api_key_requires_live_admitted_caller_ownership() -> Result<()> {
    with_bound_terminal_dispatch(|pool, mut context, dispatch| async move {
        assert_api_key_refusal(&pool, "missing-receipt", context.clone()).await?;
        context.dispatch_authority = Some(dispatch.authority().clone());

        let mut mismatched = context.clone();
        mismatched.session_id = Some(TARGET.into());
        assert_api_key_refusal(&pool, "mismatched-admitted-session", mismatched).await?;

        let mut browser = context.clone();
        browser.caller = Some(ToolCaller::Browser {
            user_id: USER.into(),
        });
        assert_api_key_refusal(&pool, "browser", browser).await?;
        let mut daemon = context.clone();
        daemon.caller = Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::Unbound { run_fact: None },
        });
        assert_api_key_refusal(&pool, "daemon-owned", daemon).await?;

        change(
            &pool,
            &format!(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ('{OTHER_USER}', 'owner-key-other@example.test', 'Other', 'fixture');
                 INSERT INTO machines (id, hostname, owner_user_id)
                 VALUES ('{OTHER_MACHINE}', 'owner-key-other', '{OTHER_USER}');
                 UPDATE sessions SET machine_id = '{OTHER_MACHINE}' WHERE id = '{CALLER}'"
            ),
        )
        .await?;
        assert_api_key_refusal(&pool, "other-owner-caller-machine", context.clone()).await?;

        change(
            &pool,
            &format!(
                "UPDATE sessions SET machine_id = '{MACHINE}' WHERE id = '{CALLER}';
                 UPDATE machines SET owner_user_id = '{OTHER_USER}' WHERE id = '{MACHINE}'"
            ),
        )
        .await?;
        let mut other_user = context.clone();
        other_user.caller = Some(ToolCaller::ApiKey {
            user_id: OTHER_USER.into(),
        });
        assert_api_key_refusal(&pool, "mismatched-receipt-user", other_user).await?;

        change(
            &pool,
            &format!(
                "UPDATE machines SET owner_user_id = '{USER}' WHERE id = '{MACHINE}';
                 UPDATE sessions SET status = 'stopped' WHERE id = '{CALLER}'"
            ),
        )
        .await?;
        assert_api_key_refusal(&pool, "ended-after-admission", context.clone()).await?;
        change(
            &pool,
            &format!("UPDATE sessions SET status = 'active' WHERE id = '{CALLER}'"),
        )
        .await?;

        let delivered = run(&pool, context.clone(), RequestCase::new(BASE, false)).await?;
        delivered.check("admitted-owner-api-key", BASE.expected(false))?;

        change(
            &pool,
            &format!(
                "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'Other');
                 UPDATE sessions SET project_id = '{OTHER_PROJECT}' WHERE id = '{TARGET}';
                 UPDATE terminals SET project_id = '{OTHER_PROJECT}' WHERE id = '{TERMINAL}'"
            ),
        )
        .await?;
        context.project_id = Some(OTHER_PROJECT.into());
        assert_api_key_refusal(&pool, "lookup-project-alone", context.clone()).await?;
        change(
            &pool,
            &format!("UPDATE sessions SET parent_session_id = '{CALLER}' WHERE id = '{TARGET}'"),
        )
        .await?;
        let related = run(&pool, context, RequestCase::new(BASE, false)).await?;
        related.check("related-owner-api-key", BASE.expected(false))?;
        drop(dispatch);
        Ok(())
    })
}

async fn assert_api_key_refusal(
    pool: &Arc<Pool>,
    id: &'static str,
    caller: ToolContext,
) -> Result<()> {
    let mut request = RequestCase::new(composer(id, Composer::Held), false);
    request.keys = "ctrl_u";
    request.literal = false;
    request.drain = true;
    let result = run(pool, caller, request).await?;
    result.check(
        id,
        Expected {
            code: UNCONFIRMED,
            ..Expected::default()
        },
    )?;
    ensure!(
        matches!(result.composer, ComposerRead::Held { .. }),
        "{id}: ledger changed"
    );
    Ok(())
}

#[test]
fn owner_api_key_holds_intermediate_ancestry_through_dispatch() -> Result<()> {
    with_bound_terminal_dispatch(|pool, mut context, dispatch| async move {
        context.dispatch_authority = Some(dispatch.authority().clone());
        context.project_id = Some(OTHER_PROJECT.into());
        change(
            &pool,
            &format!(
                "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'Other');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, parent_session_id)
                 VALUES ('{ANCESTRY_BRIDGE}', 'ancestry-bridge', '{MACHINE}', 'codex',
                         '{PROJECT}', 'active', '{CALLER}');
                 UPDATE sessions SET project_id = '{OTHER_PROJECT}', parent_session_id = '{ANCESTRY_BRIDGE}'
                 WHERE id = '{TARGET}';
                 UPDATE terminals SET project_id = '{OTHER_PROJECT}' WHERE id = '{TERMINAL}'"
            ),
        )
        .await?;

        let cleared = Case {
            id: "api-key-ancestry-cleared",
            ..BASE
        };
        let mut request = RequestCase::new(cleared, false);
        request.race = Some(Boundary::BeforeWrite);
        let result = run(&pool, context.clone(), request).await?;
        result.check(
            cleared.id,
            Expected {
                code: UNCONFIRMED,
                foreground: 1,
                frames: 1,
                ..Expected::default()
            },
        )?;
        ensure!(result.counts.fired == Some(Boundary::BeforeWrite));

        change(
            &pool,
            &format!(
                "UPDATE sessions SET parent_session_id = '{CALLER}' WHERE id = '{ANCESTRY_BRIDGE}'"
            ),
        )
        .await?;
        let locked = Case {
            id: "api-key-ancestry-locked",
            ..BASE
        };
        let delivered = run(&pool, context, RequestCase::new(locked, false)).await?;
        delivered.check(locked.id, locked.expected(false))?;
        ensure!(
            delivered.counts.ancestry_locked,
            "qualifying intermediate session was writable inside guarded dispatch"
        );
        change(
            &pool,
            &format!("UPDATE sessions SET parent_session_id = NULL WHERE id = '{ANCESTRY_BRIDGE}'"),
        )
        .await?;
        drop(dispatch);
        Ok(())
    })
}

#[test]
fn inactive_send_keys_rows_have_no_effects() -> Result<()> {
    with_bound_terminal(|pool, context| async move {
        let mut failures = Vec::new();
        for (id, session) in [("inactive-caller", CALLER), ("inactive-target", TARGET)] {
            change(
                &pool,
                &format!("UPDATE sessions SET status = 'stopped' WHERE id = '{session}'"),
            )
            .await?;
            for (keys, drain) in [("ctrl_u", true), ("enter", false)] {
                let mut request = RequestCase::new(composer(id, Composer::Held), false);
                request.keys = keys;
                request.literal = false;
                request.drain = drain;
                let result = run(&pool, caller(context.clone()), request).await?;
                let expected = Expected {
                    code: UNCONFIRMED,
                    ..Expected::default()
                };
                if let Err(error) = result.check(&format!("{id}/{keys}"), expected) {
                    failures.push(error.to_string());
                }
                if !matches!(result.composer, ComposerRead::Held { .. }) {
                    failures.push(format!("{id}: ledger changed"));
                }
            }
            change(
                &pool,
                &format!("UPDATE sessions SET status = 'active' WHERE id = '{session}'"),
            )
            .await?;
        }
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    })
}

#[test]
fn bound_gate_effects() -> Result<()> {
    with_bound_terminal(|pool, context| async move {
        let mut failures = Vec::new();
        for (boundary, foreground, frames, drain) in [
            (Boundary::BeforeForeground, 0, 0, false),
            (Boundary::AfterForeground, 1, 0, false),
            (Boundary::AfterFrame, 1, 1, true),
            (Boundary::BeforeDrain, 1, 1, true),
            (Boundary::BeforeWrite, 1, 1, false),
            (Boundary::LedgerBeforeDrain, 1, 1, true),
            (Boundary::ModalBeforeDrain, 1, 1, true),
            (Boundary::RouteBeforeWrite, 1, 1, false),
            (Boundary::EpochBeforeWrite, 1, 1, false),
        ] {
            let mut request = RequestCase::new(
                if drain {
                    composer("held", Composer::Held)
                } else {
                    BASE
                },
                false,
            );
            request.race = Some(boundary);
            request.drain = drain;
            if drain {
                request.keys = "ctrl_u";
                request.literal = false;
            }
            let outcome = run(&pool, caller(context.clone()), request).await?;
            assert_eq!(
                outcome.counts.fired,
                Some(boundary),
                "race did not reach its checkpoint"
            );
            let expected = Expected {
                code: UNCONFIRMED,
                foreground,
                frames,
                ..Expected::default()
            };
            if let Err(error) = outcome.check(&format!("{boundary:?}"), expected) {
                failures.push(error.to_string());
            }
            change(
                &pool,
                &format!("UPDATE terminals SET session_id = '{TARGET}' WHERE id = '{TERMINAL}'"),
            )
            .await?;
        }
        change(&pool, &format!("UPDATE terminals SET session_id = NULL WHERE id = '{TERMINAL}'; UPDATE sessions SET terminal_context = '{{\"gobby_terminal_id\":\"{TERMINAL}\"}}' WHERE id = '{TARGET}'")).await?;
        let mut request = RequestCase::new(composer("unbound", Composer::Held), false);
        request.keys = "ctrl_u";
        request.literal = false;
        request.drain = true;
        let result = run(&pool, caller(context), request).await?;
        result.check(
            "context-only",
            Expected {
                code: NO_PANE,
                ..Expected::default()
            },
        )?;
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    })
}

#[test]
fn gate_held_drain() -> Result<()> {
    with_bound_terminal(|pool, context| async move {
        let mut failures = Vec::new();
        for (id, keys, literal, state, drain) in [
            ("compact-lower", "ctrl_u", false, Composer::Held, true),
            ("compact-upper", "CTRL_U", false, Composer::Held, true),
            ("held-wake", "ctrl_k", false, Composer::Held, true),
            ("backspace", "backspace", false, Composer::Held, true),
            ("delete", "delete", false, Composer::Held, true),
            ("missing-final-frame", "ctrl_u", false, Composer::Held, true),
            ("clear-with-enter", "ctrl_u\n", true, Composer::Held, false),
            ("text", "/compact", true, Composer::Held, false),
            ("enter", "enter", false, Composer::Held, false),
            ("escape", "escape", false, Composer::Held, false),
            ("operator-clear", "ctrl_u", false, Composer::Draft, false),
        ] {
            let case = composer(id, state);
            let mut request = RequestCase::new(case, false);
            request.keys = keys;
            request.literal = literal;
            request.drain = drain;
            request.release_during_clear = id == "compact-lower";
            request.readback = (id == "missing-final-frame").then_some("");
            let result = run(&pool, caller(context.clone()), request).await?;
            let mut expected = case.expected(false);
            if drain {
                expected
                    .clears
                    .push("\x7f".repeat(held_payload(id).chars().count()));
                for _ in 0..8 {
                    expected
                        .clears
                        .extend(["ctrl_u", "ctrl_k", "backspace", "delete"].map(str::to_owned));
                }
                expected.readback = true;
                if result.composer != ComposerRead::Empty {
                    failures.push(format!("{id}: held text survived"));
                }
            }
            if let Err(error) = result.check(id, expected) {
                failures.push(error.to_string());
            }
        }
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    })
}

#[test]
fn owner_clear_keeps_its_admitted_fence_after_lease_rotation() -> Result<()> {
    with_bound_terminal(|pool, context| async move {
        change(
            &pool,
            &format!(
                "INSERT INTO deployment_runtime
                     (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ('{FENCE_DEPLOYMENT}', 1, 'fixture')"
            ),
        )
        .await?;
        pool.rebind_fence(WriteFence::new(FENCE_DEPLOYMENT, 1));
        let captured = pool.capture_fence();
        let id = "owner-fence-lost";
        let mut request = RequestCase::new(composer(id, Composer::Held), false);
        request.keys = "ctrl_u";
        request.literal = false;
        request.drain = true;
        request.race = Some(Boundary::BeforeForeground);
        let result = captured.scope(run(&pool, caller(context), request)).await?;
        result.check(
            id,
            Expected {
                code: UNCONFIRMED,
                ..Expected::default()
            },
        )?;
        ensure!(result.counts.fired == Some(Boundary::BeforeForeground));
        ensure!(matches!(result.composer, ComposerRead::Held { .. }));
        Ok(())
    })
}

#[test]
fn cancelled_owner_clear_holds_writer_and_binding_until_settlement() -> Result<()> {
    with_bound_terminal(|pool, context| async move {
        let id = "cancelled-owner-clear";
        let mut request = RequestCase::new(composer(id, Composer::Held), false);
        request.keys = "ctrl_u";
        request.literal = false;
        request.drain = true;
        request.cancel_during_clear = true;

        let result = run(&pool, caller(context), request).await?;
        ensure!(
            result.ops.is_empty(),
            "cancelled Owner clear used the worker"
        );
        ensure!(
            result.counts.foreground == 1,
            "foreground was not checked once"
        );
        ensure!(
            result.counts.frames > 1,
            "clear did not reach its final readback"
        );
        ensure!(
            result.counts.clears == ["\x7f".repeat(held_payload(id).chars().count())],
            "cancelled clear dispatched an unexpected number of steps or the wrong payload"
        );
        ensure!(
            result.counts.writes.is_empty(),
            "cancelled clear wrote extra input"
        );
        ensure!(
            result.composer == ComposerRead::Empty,
            "clear left the composer held"
        );
        Ok(())
    })
}

#[test]
fn gate_does_not_repeat_or_settle_a_clear_with_an_unknown_ack() -> Result<()> {
    with_bound_terminal(|pool, context| async move {
        let mut request = RequestCase::new(composer("unknown-clear-ack", Composer::Held), false);
        request.keys = "ctrl_u";
        request.literal = false;
        request.drain = true;
        request.uncertain_clear = true;
        let result = run(&pool, caller(context), request).await?;
        assert_eq!(result.answer["indeterminate"], true);
        assert_eq!(result.answer["success"], false);
        assert!(matches!(result.composer, ComposerRead::Held { .. }));
        assert_eq!(result.counts.foreground, 2);
        assert_eq!(result.counts.frames, 2);
        assert_eq!(result.counts.clears, ["\x7f".repeat(8)]);
        assert!(result.counts.writes.is_empty() && result.ops.is_empty());
        Ok(())
    })
}

#[test]
fn gate_verifies_drain_readback_and_rechecks_before_settlement() -> Result<()> {
    with_bound_terminal(|pool, context| async move {
        for (id, expected_code) in [
            ("visible-draft", BUSY),
            ("newer-operator-input", UNCONFIRMED),
            ("uncertain-readback-host", UNCONFIRMED),
        ] {
            let settled_race = id == "newer-operator-input";
            let mut request = RequestCase::new(composer(id, Composer::Held), false);
            request.keys = "ctrl_u";
            request.literal = false;
            request.drain = true;
            if settled_race {
                request.race = Some(Boundary::BeforeSettlement);
            } else if id == "visible-draft" {
                request.readback =
                    Some("────────────────────\n❯ still present\n────────────────────");
            }
            let result = run(&pool, caller(context.clone()), request).await?;
            assert_eq!(
                result.counts.fired,
                settled_race.then_some(Boundary::BeforeSettlement)
            );
            let mut expected = Expected {
                code: expected_code,
                foreground: 1,
                frames: 1,
                readback: true,
                recovery: (expected_code == BUSY)
                    .then_some("send_keys(keys='ctrl_u', literal=false)"),
                clears: vec!["\x7f".repeat(8)],
            };
            for _ in 0..8 {
                expected
                    .clears
                    .extend(["ctrl_u", "ctrl_k", "backspace", "delete"].map(str::to_owned));
            }
            result.check(id, expected)?;
            if settled_race {
                assert!(matches!(result.composer, ComposerRead::Draft { .. }));
            } else {
                assert!(matches!(result.composer, ComposerRead::Held { .. }));
            }
        }
        Ok(())
    })
}

#[test]
fn gate_empty_ledger_safety() {
    let outcome = replay(
        [
            foreground("bare-shell", SHELL, Foreground::Shell),
            frame("credential", CREDENTIAL, "Password:"),
            frame(
                "visible-draft",
                BUSY,
                "────────────────────\n❯ unfinished\n────────────────────",
            ),
        ],
        true,
    );
    assert!(outcome.is_ok(), "{outcome:?}");
}
