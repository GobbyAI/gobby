//! Render context construction and environment filtering, pinned to
//! `src/gobby/workflows/pipeline/renderer.py` (`_filter_env`, `host_local_today`,
//! `StepRenderer.build_render_context`) and `tests/workflows/test_pipeline_renderer.py:12-81`.

use std::collections::BTreeSet;
use std::sync::Arc;

use gobby_pipelines::render::{
    RenderFailure, StepRenderCause, StepRenderer, filter_env, host_local_today,
};
use gobby_workflows::templates::{RenderError, Templates};
use serde_json::{Map, Value, json};

const TODAY: &str = "2026-03-04";
const DATABASE_CREDENTIAL_NAMES: [&str; 4] = [
    "DATABASE_URL",
    "GCODE_DATABASE_URL",
    "GOBBY_POSTGRES_DSN",
    "GOBBY_DATABASE_URL",
];
const DATABASE_SECRET: &str = "postgresql://seat-must-not-see-this@example.invalid/daemon";
const VISIBLE: &str = "visible-sentinel-5d1c";
const HIDDEN: &str = "hidden-sentinel-9e2a";

fn pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
    entries
        .iter()
        .map(|&(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

fn keys(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|&name| name.to_owned()).collect()
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn engine() -> Option<Arc<Templates>> {
    Some(Arc::new(Templates::new()))
}

/// renderer.py:93-98; test_pipeline_renderer.py:12-33.
#[test]
fn filter_env_excludes_sensitive_names_and_segments() {
    let env = pairs(&[
        ("PASSWORD", "exact-password"),
        ("token", "lowercase-token"),
        ("SECRET_STUFF", "prefixed-secret"),
        ("MY_SECRET_VALUE", "infix-secret"),
        ("mixed_ToKeN_value", "mixed-case-token"),
        ("GH_PAT", "token-alias"),
        ("AWS_SECRET_ACCESS_KEY", "known-sensitive-name"),
        ("database_url", "case-insensitive-sensitive-name"),
        ("PATH", "/usr/bin"),
        ("TOKENIZER_MODEL", "safe-tokenizer"),
        ("MONKEY", "safe-key-substring"),
        ("PUBLIC_URL", "https://example.test"),
    ]);

    assert_eq!(
        filter_env(env, None),
        pairs(&[
            ("PATH", "/usr/bin"),
            ("TOKENIZER_MODEL", "safe-tokenizer"),
            ("MONKEY", "safe-key-substring"),
            ("PUBLIC_URL", "https://example.test"),
        ])
    );
}

/// renderer.py:46-59, 97: segments split on `_` only, so `-` joins a word and an empty
/// segment never hides a name; every listed segment hides in any case.
#[test]
fn filter_env_splits_segments_on_underscores_only() {
    let env = pairs(&[
        ("KEYBOARD", "kept-keyboard"),
        ("MY_KEY_ID", "hidden-key"),
        ("api_key", "hidden-api-key"),
        ("x_oauth", "hidden-oauth"),
        ("A__TOKEN", "hidden-double-underscore"),
        ("TOKEN_", "hidden-trailing-underscore"),
        ("PATHS", "kept-paths"),
        ("PAT", "hidden-pat"),
        ("PASSWORDS", "kept-passwords"),
        ("x-token", "kept-hyphenated"),
        ("AUTHOR", "kept-author"),
        ("auth", "hidden-auth"),
        ("CREDENTIALS_FILE", "hidden-credentials"),
        ("SERVICE_CREDENTIAL", "hidden-credential"),
        ("PRIVATE-KEY", "kept-hyphenated-key"),
        ("OAUTH_TOKEN", "hidden-oauth-token"),
        ("AUTH_TOKEN", "hidden-auth-token"),
    ]);

    assert_eq!(
        filter_env(env, None),
        pairs(&[
            ("KEYBOARD", "kept-keyboard"),
            ("PATHS", "kept-paths"),
            ("PASSWORDS", "kept-passwords"),
            ("x-token", "kept-hyphenated"),
            ("AUTHOR", "kept-author"),
            ("PRIVATE-KEY", "kept-hyphenated-key"),
        ])
    );
}

/// renderer.py:87-92; test_pipeline_renderer.py:36-46.
#[test]
fn filter_env_explicit_allowlist_can_include_sensitive_names() {
    let env = pairs(&[
        ("PASSWORD", "allowed-secret"),
        ("PATH", "/usr/bin"),
        ("HOME", "/home/test"),
    ]);

    assert_eq!(
        filter_env(env, Some(&keys(&["PASSWORD", "PATH"]))),
        pairs(&[("PASSWORD", "allowed-secret"), ("PATH", "/usr/bin")])
    );
}

/// renderer.py:91: allowlist membership is exact, while the database credential check
/// upper-cases the name.
#[test]
fn filter_env_allowlist_is_exact_and_withholds_credentials_in_any_case() {
    let env = pairs(&[
        ("PATH", "/upper/bin"),
        ("path", "/lower/bin"),
        ("database_url", DATABASE_SECRET),
        ("HOME", "/home/test"),
    ]);

    assert_eq!(
        filter_env(env, Some(&keys(&["path", "database_url", "HOME"]))),
        pairs(&[("path", "/lower/bin"), ("HOME", "/home/test")])
    );
}

/// renderer.py:61-63, 87-92; test_pipeline_renderer.py:49-59.
#[test]
fn filter_env_withholds_database_credential_even_when_allowlisted() {
    for name in DATABASE_CREDENTIAL_NAMES {
        let env = pairs(&[(name, DATABASE_SECRET), ("PATH", "/usr/bin")]);

        assert_eq!(
            filter_env(env, Some(&keys(&[name, "PATH"]))),
            pairs(&[("PATH", "/usr/bin")]),
            "{name}"
        );
    }
}

/// renderer.py:66-73, 93-98; test_pipeline_renderer.py:62-67.
#[test]
fn filter_env_withholds_database_credential_by_default() {
    for name in DATABASE_CREDENTIAL_NAMES {
        let env = pairs(&[(name, DATABASE_SECRET), ("PATH", "/usr/bin")]);

        assert_eq!(
            filter_env(env, None),
            pairs(&[("PATH", "/usr/bin")]),
            "{name}"
        );
    }
}

/// renderer.py:142; test_pipeline_renderer.py:70-81 (secret pin): an allowlisted database
/// credential never reaches the render context or a rendered template.
#[test]
fn renderer_withholds_database_credential_from_step_environment() {
    for name in DATABASE_CREDENTIAL_NAMES {
        let renderer = StepRenderer::new(engine())
            .with_allowed_env_keys(keys(&[name, "PATH"]))
            .with_env(pairs(&[(name, DATABASE_SECRET), ("PATH", "/usr/bin")]))
            .with_today(TODAY);

        let context = renderer.build_render_context(&Map::new());

        assert_eq!(
            context.get("env"),
            Some(&json!({"PATH": "/usr/bin"})),
            "{name}"
        );
        assert_eq!(
            renderer.render_string("{{ env.PATH }}", &context),
            Ok("/usr/bin".to_owned())
        );
        let rendered = renderer.render_string("{{ env }}", &context);
        assert!(
            matches!(&rendered, Ok(text) if text.contains("/usr/bin") && !text.contains(DATABASE_SECRET)),
            "{name}: {rendered:?}"
        );
    }
}

/// renderer.py:132-161: the listed context fields, the filtered environment, `today`,
/// `_string_inputs` and each step id as a top-level name; nothing else is copied.
#[test]
fn render_context_carries_fields_and_flattens_steps() {
    let renderer = StepRenderer::new(None)
        .with_env(pairs(&[("PATH", "/usr/bin")]))
        .with_today(TODAY);
    let context = object(json!({
        "inputs": {"name": "zed"},
        "steps": {"alpha": {"status": "completed", "output": {"v": 1}}},
        "session_id": "session-child",
        "parent_session_id": "session-parent",
        "project_id": "project-1",
        "project_path": "/synthetic/checkout",
        "current_branch": "synthetic-branch",
        "invocation_id": "invocation-1",
        "_string_inputs": ["name"],
        "unlisted": "not copied",
    }));

    assert_eq!(
        renderer.build_render_context(&context),
        object(json!({
            "inputs": {"name": "zed"},
            "steps": {"alpha": {"status": "completed", "output": {"v": 1}}},
            "env": {"PATH": "/usr/bin"},
            "session_id": "session-child",
            "parent_session_id": "session-parent",
            "project_id": "project-1",
            "project_path": "/synthetic/checkout",
            "current_branch": "synthetic-branch",
            "invocation_id": "invocation-1",
            "today": TODAY,
            "_string_inputs": ["name"],
            "alpha": {"status": "completed", "output": {"v": 1}},
        }))
    );
}

/// renderer.py:138-151: missing fields default to empty inputs and steps, null session and
/// project fields, and no string inputs.
#[test]
fn render_context_defaults_missing_fields() {
    let renderer = StepRenderer::new(None)
        .with_env(Vec::new())
        .with_today(TODAY);

    assert_eq!(
        renderer.build_render_context(&Map::new()),
        object(json!({
            "inputs": {},
            "steps": {},
            "env": {},
            "session_id": null,
            "parent_session_id": null,
            "project_id": null,
            "project_path": null,
            "current_branch": null,
            "invocation_id": null,
            "today": TODAY,
            "_string_inputs": [],
        }))
    );
}

/// renderer.py:101-115, 153-160 (secret pin): a step whose id is a reserved context key is not
/// flattened, so no step output can replace the filtered environment, the day or the inputs.
#[test]
fn reserved_step_ids_never_shadow_context_fields() {
    let renderer = StepRenderer::new(None)
        .with_env(pairs(&[("PATH", "/usr/bin")]))
        .with_today(TODAY);
    let steps = json!({
        "env": {"output": {"PATH": "/forged/bin"}},
        "today": {"output": "1999-01-01"},
        "inputs": {"output": "forged-inputs"},
        "steps": {"output": "forged-steps"},
        "_string_inputs": {"output": ["forged"]},
        "session_id": {"output": "forged-session"},
        "parent_session_id": {"output": "forged-parent"},
        "project_id": {"output": "forged-project"},
        "project_path": {"output": "/forged"},
        "current_branch": {"output": "forged-branch"},
        "invocation_id": {"output": "forged-invocation"},
        "beta": {"output": {"ok": true}},
    });
    let context = object(json!({
        "inputs": {"real": true},
        "steps": steps,
        "session_id": "session-real",
        "project_path": "/real",
    }));

    let rendered = renderer.build_render_context(&context);

    assert_eq!(rendered.get("env"), Some(&json!({"PATH": "/usr/bin"})));
    assert_eq!(
        rendered,
        object(json!({
            "inputs": {"real": true},
            "steps": steps,
            "env": {"PATH": "/usr/bin"},
            "session_id": "session-real",
            "parent_session_id": null,
            "project_id": null,
            "project_path": "/real",
            "current_branch": null,
            "invocation_id": null,
            "today": TODAY,
            "_string_inputs": [],
            "beta": {"output": {"ok": true}},
        }))
    );
}

/// renderer.py:142 (secret pin): an injected environment replaces the process environment, so
/// a render sees only what the caller supplied after filtering.
#[test]
fn injected_environment_replaces_process_environment() {
    let renderer = StepRenderer::new(None)
        .with_env(pairs(&[("SYNTH_ONLY_VAR", "synthetic")]))
        .with_today(TODAY);

    assert_eq!(
        renderer.build_render_context(&Map::new()).get("env"),
        Some(&json!({"SYNTH_ONLY_VAR": "synthetic"}))
    );
}

/// renderer.py:142: without an injected environment the render reads the process
/// environment through the same filter.
#[test]
fn process_environment_is_filtered_without_injection() {
    let process: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    let expected: Map<String, Value> = filter_env(process, None)
        .into_iter()
        .map(|(key, value)| (key, Value::String(value)))
        .collect();

    assert!(
        expected.contains_key("PATH"),
        "the filter keeps the test process PATH"
    );
    let context = StepRenderer::new(None)
        .with_today(TODAY)
        .build_render_context(&Map::new());
    // Compare without printing either map: a mismatch must not dump real environment values.
    let matches = context.get("env") == Some(&Value::Object(expected));
    assert!(
        matches,
        "render context env differs from the filtered process environment"
    );
}

/// renderer.py:28-30, 149: `today` is the host-local ISO date unless injected.
#[test]
fn render_context_today_is_injected_or_host_local() {
    let today = host_local_today();

    assert_eq!(today.len(), 10, "{today:?}");
    assert!(
        today.char_indices().all(|(index, character)| {
            if index == 4 || index == 7 {
                character == '-'
            } else {
                character.is_ascii_digit()
            }
        }),
        "{today:?}"
    );
    let injected = StepRenderer::new(None)
        .with_env(Vec::new())
        .with_today(TODAY)
        .build_render_context(&Map::new());
    assert_eq!(injected.get("today"), Some(&json!(TODAY)));
    let host = StepRenderer::new(None)
        .with_env(Vec::new())
        .build_render_context(&Map::new());
    assert_eq!(host.get("today"), Some(&json!(host_local_today())));
}

/// renderer.py:173, 229 and pipeline_executor_outputs.py:53: whether an engine is set.
#[test]
fn has_templates_reports_the_engine() {
    assert!(StepRenderer::new(engine()).has_templates());
    assert!(!StepRenderer::new(None).has_templates());
}

/// Secret pin: `Debug` names no environment variable or value, and a hidden variable is
/// undefined to templates (strict undefined, templates.py:105-110).
#[test]
fn renderer_debug_and_templates_never_expose_hidden_environment() {
    let renderer = StepRenderer::new(engine())
        .with_env(pairs(&[
            ("SYNTH_VISIBLE", VISIBLE),
            ("SYNTH_API_TOKEN", HIDDEN),
        ]))
        .with_today(TODAY);
    let context = renderer.build_render_context(&Map::new());

    assert_eq!(context.get("env"), Some(&json!({"SYNTH_VISIBLE": VISIBLE})));
    assert_eq!(
        renderer.render_string("${{ env.SYNTH_VISIBLE }}", &context),
        Ok(VISIBLE.to_owned())
    );
    let hidden = renderer.render_string("${{ env.SYNTH_API_TOKEN }}", &context);
    assert!(
        matches!(
            &hidden,
            Err(RenderFailure::Template(RenderError::Undefined(_)))
        ),
        "{hidden:?}"
    );
    let debug = format!("{renderer:?}");
    assert!(
        !debug.contains(VISIBLE) && !debug.contains(HIDDEN) && !debug.contains("SYNTH_"),
        "{debug}"
    );
}

/// Secret pin: a template error over an exposed variable does not echo its value in Display
/// or Debug, from `render_string` or from `render_step`.
#[test]
fn render_errors_do_not_echo_environment_values() {
    let renderer = StepRenderer::new(engine())
        .with_env(pairs(&[("SYNTH_VISIBLE", VISIBLE)]))
        .with_today(TODAY);
    let context = renderer.build_render_context(&Map::new());

    let result = renderer.render_string("{{ env.SYNTH_VISIBLE + 1 }}", &context);
    assert!(
        matches!(&result, Err(RenderFailure::Template(_))),
        "{result:?}"
    );
    if let Err(error) = &result {
        let text = format!("{error} {error:?}");
        assert!(!text.contains(VISIBLE), "{text}");
    }

    let step = json!({
        "id": "leak", "exec": "echo ${{ env.SYNTH_VISIBLE + 1 }}", "prompt": null,
        "invoke_pipeline": null, "mcp": null, "wait": null, "condition": null,
        "approval": null, "tools": [], "input": null, "timeout_seconds": null,
    });
    let rendered = renderer.render_step(&step, &Map::new());
    assert!(
        matches!(&rendered, Err(error) if error.step_id == "leak"
            && matches!(error.cause, StepRenderCause::Render(RenderFailure::Template(_)))),
        "{rendered:?}"
    );
    if let Err(error) = &rendered {
        let text = format!("{error} {error:?}");
        assert!(!text.contains(VISIBLE), "{text}");
    }
}

fn workflow_engine_context(renderer: &StepRenderer) -> Map<String, Value> {
    renderer.build_render_context(&object(json!({
        "inputs": {"flag": true, "off": false, "text": "build v42 ok", "cmd": "run it's"},
        "steps": {},
    })))
}

/// templates.py:76-90: the pipeline engine trims the newline after a block tag and strips
/// the indentation before it (`trim_blocks`, `lstrip_blocks`).
#[test]
fn render_string_trims_and_lstrips_block_tags() {
    let renderer = StepRenderer::new(engine())
        .with_env(Vec::new())
        .with_today(TODAY);
    let context = workflow_engine_context(&renderer);

    assert_eq!(
        renderer.render_string("{% if inputs.flag %}\nyes\n{% endif %}\nend", &context),
        Ok("yes\nend".to_owned())
    );
    assert_eq!(
        renderer.render_string(
            "  {% if inputs.off %}\nno\n  {% else %}\nfallback\n  {% endif %}\nend",
            &context
        ),
        Ok("fallback\nend".to_owned())
    );
}

/// templates.py:37-61, 87-89: the pipeline engine registers `regex_search`, `regex_replace`
/// and `shlex_quote`, and stays strict about undefined names inside a filter.
#[test]
fn render_string_supports_workflow_filters_strictly() {
    let renderer = StepRenderer::new(engine())
        .with_env(Vec::new())
        .with_today(TODAY);
    let context = workflow_engine_context(&renderer);

    assert_eq!(
        renderer.render_string(r"{{ inputs.text | regex_search('v(\d+)') }}", &context),
        Ok("42".to_owned())
    );
    assert_eq!(
        renderer.render_string(r"{{ inputs.text | regex_replace('\d', '#') }}", &context),
        Ok("build v## ok".to_owned())
    );
    assert_eq!(
        renderer.render_string("{{ inputs.cmd | shlex_quote }}", &context),
        Ok(r#"'run it'"'"'s'"#.to_owned())
    );
    let undefined = renderer.render_string("{{ missing_name | shlex_quote }}", &context);
    assert!(
        matches!(
            &undefined,
            Err(RenderFailure::Template(RenderError::Undefined(_)))
        ),
        "{undefined:?}"
    );
}
