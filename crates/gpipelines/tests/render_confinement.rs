//! Confinement pins for the step renderer: template errors carry no rendered values, and the
//! checkout file probe never resolves through a path outside the checkout.

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(unix)]
use gobby_pipelines::render::project_file_exists;
use gobby_pipelines::render::{RenderFailure, StepRenderCause, StepRenderer};
use gobby_workflows::templates::{RenderError, Templates};
use serde_json::{Map, json};

const NUMBER_CANARY: &str = "48213977";
const KEY_CANARY: &str = "canary-key-7f3a";

fn renderer() -> StepRenderer {
    StepRenderer::new(Some(Arc::new(Templates::new())))
        .with_env(vec![
            ("SYNTH_NUMBER".to_owned(), format!("-{NUMBER_CANARY}")),
            ("SYNTH_NAME".to_owned(), KEY_CANARY.to_owned()),
        ])
        .with_today("2026-03-04")
}

fn assert_value_free(text: &str) {
    assert!(
        !text.contains(NUMBER_CANARY) && !text.contains(KEY_CANARY),
        "{text}"
    );
}

/// A filter argument and a lookup key taken from the environment do not reach the error's
/// Display or Debug, from `render_string` or from `render_step`.
#[test]
fn template_errors_carry_no_rendered_values() {
    let renderer = renderer();
    let context = renderer.build_render_context(&Map::new());

    let filter = renderer.render_string("{{ 'abc' | truncate(env.SYNTH_NUMBER | int) }}", &context);
    assert!(
        matches!(
            &filter,
            Err(RenderFailure::Template(RenderError::Template(_)))
        ),
        "{filter:?}"
    );
    let lookup = renderer.render_string("{{ env[env.SYNTH_NAME] }}", &context);
    assert!(
        matches!(
            &lookup,
            Err(RenderFailure::Template(RenderError::Undefined(_)))
        ),
        "{lookup:?}"
    );
    for error in [&filter, &lookup]
        .into_iter()
        .flat_map(|result| result.as_ref().err())
    {
        assert_value_free(&format!("{error} {error:?}"));
    }

    let step = json!({
        "id": "canary", "exec": "echo ${{ 'abc' | truncate(env.SYNTH_NUMBER | int) }}",
        "prompt": null, "invoke_pipeline": null, "mcp": null, "wait": null, "condition": null,
        "approval": null, "tools": [], "input": null, "timeout_seconds": null,
    });
    let rendered = renderer.render_step(&step, &Map::new());
    assert!(
        matches!(&rendered, Err(error) if error.step_id == "canary"
            && matches!(error.cause, StepRenderCause::Render(RenderFailure::Template(_)))),
        "{rendered:?}"
    );
    if let Err(error) = &rendered {
        assert_value_free(&format!("{error} {error:?}"));
    }
}

#[cfg(unix)]
fn scratch(name: &str) -> PathBuf {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("render-confinement-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("checkout").join("sub")).expect("create scratch checkout");
    base
}

/// Resolution stops at the checkout boundary: a `..` above it or a symlink leaving it is
/// refused even when later components lead back inside, while symlinks that stay inside, by
/// relative or absolute target, still resolve.
#[cfg(unix)]
#[test]
fn file_probe_never_resolves_through_outside_paths() {
    use std::os::unix::fs::symlink;

    let base = scratch("boundary");
    let root = base.join("checkout");
    fs::write(root.join("f.md"), "inside\n").expect("write inside file");
    fs::write(base.join("outside.md"), "outside\n").expect("write outside file");
    symlink("f.md", root.join("relative-link.md")).expect("relative link");
    symlink(root.join("f.md"), root.join("absolute-link.md")).expect("absolute link");
    symlink("../f.md", root.join("sub").join("up-link.md")).expect("upward link");
    symlink("sub", root.join("dir-link")).expect("directory link");
    symlink("relative-link.md", root.join("chain-link.md")).expect("chained link");
    symlink(&base, root.join("out-dir")).expect("outside directory link");
    symlink("../outside.md", root.join("escape-link.md")).expect("escaping link");
    symlink("loop-b", root.join("loop-a")).expect("loop link a");
    symlink("loop-a", root.join("loop-b")).expect("loop link b");
    let root_text = root.to_string_lossy().into_owned();
    let project = Some(root_text.as_str());

    for relative in [
        "relative-link.md",
        "absolute-link.md",
        "sub/up-link.md",
        "dir-link/up-link.md",
        "chain-link.md",
        "missing/../f.md",
    ] {
        assert!(project_file_exists(project, relative), "{relative}");
    }
    for relative in [
        "../checkout/f.md",
        "sub/../../checkout/f.md",
        "out-dir/checkout/f.md",
        "out-dir/outside.md",
        "escape-link.md",
        "loop-a",
        "dir-link",
    ] {
        assert!(!project_file_exists(project, relative), "{relative}");
    }
}
