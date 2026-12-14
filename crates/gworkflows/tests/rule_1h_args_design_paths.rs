use gobby_workflows::condition::helpers::is_helper;
use gobby_workflows::condition::value::Value;
use gobby_workflows::condition::{Args, Cause, Condition, ConditionError, HelperFuture, Scope};

struct ArgumentScope;

impl Scope for ArgumentScope {
    fn variable(&self, _name: &str) -> Option<Value> {
        None
    }

    fn has_function(&self, name: &str) -> bool {
        is_helper(name)
    }

    fn call<'a>(&'a mut self, name: &'a str, _args: Args) -> HelperFuture<'a> {
        panic!("argument-only helper reached the host: {name}");
    }
}

async fn evaluate(source: &str) -> Result<Value, ConditionError> {
    Condition::prepare(source, &is_helper)
        .expect("registered helper prepares")
        .evaluate(&mut ArgumentScope)
        .await
}

fn matches_outcome(actual: &Result<Value, ConditionError>, expected: Option<bool>) -> bool {
    match (actual, expected) {
        (Ok(Value::Bool(actual)), Some(expected)) => *actual == expected,
        (Err(ConditionError::Deterministic(error)), None) => error.cause == Cause::Helper,
        _ => false,
    }
}

#[tokio::test]
async fn claude_memory_requires_a_supported_directory_layout() {
    let cases = [
        (
            r"{'canonical_file_path': '.claude/memory/project.md'}, {}",
            Some(true),
        ),
        (r"{}, {'path': '.claude/memory'}", Some(true)),
        (r"{}, {'file_path': '.claude/plans/design.md'}", Some(false)),
        (
            r"{'canonical_file_paths': ['docs/memory/project.md']}, {}",
            Some(false),
        ),
        (
            r"{}, {'file_path': '.claude/projects/synthetic-project/memory/MEMORY.md'}",
            Some(true),
        ),
        (
            r"{}, {'path': '.claude/projects/synthetic-project/memory'}",
            Some(true),
        ),
        (
            r"{}, {'file_path': '.claude/worktrees/synthetic-task/src/gobby/memory/dream/task.py'}",
            Some(false),
        ),
        (
            r"{}, {'file_path': '.claude/projects/synthetic-project/transcript.jsonl'}",
            Some(false),
        ),
        (
            r"{'canonical_file_path': 'nested\\.claude\\memory\\notes.md'}, {}",
            Some(true),
        ),
        (
            r"{'canonical_file_path': '.claude//projects///synthetic-project//memory'}, {}",
            Some(true),
        ),
        (
            r"{'canonical_file_path': '.claude/projects/memory'}, {}",
            Some(false),
        ),
        (
            r"{'canonical_file_path': '.claude/projects/group/repo/memory'}, {}",
            Some(false),
        ),
        (
            r"{'canonical_file_path': '.Claude/memory/notes.md'}, {}",
            Some(false),
        ),
        (
            r"{'canonical_file_path': 'fake.claude/memory/notes.md'}, {}",
            Some(false),
        ),
        (
            r"{'canonical_file_path': '.claude/memory-store/notes.md'}, {}",
            Some(false),
        ),
        (
            r"{'canonical_file_path': '.claude/other/../memory/notes.md'}, {}",
            Some(false),
        ),
        (
            r"{'canonical_file_paths': (None, '  .claude/memory/notes.md  ')}, {}",
            Some(false),
        ),
        (
            r"{}, {'file_path': '  .claude/memory/notes.md  '}",
            Some(true),
        ),
        (r"None, {'pattern': '.claude/memory/*.md'}", Some(true)),
        (
            r"None, {'file_paths': ('docs/notes.md', '.claude/memory/task.md')}",
            Some(true),
        ),
        (
            r"None, {'changes': [{'path': '.claude/memory/task.md'}]}",
            Some(true),
        ),
        (r"None, [{'path': '.claude/memory/task.md'}]", Some(true)),
        (r"False, {'path': '.claude/memory'}", Some(true)),
        (r"{}, ' .claude/memory '", Some(false)),
        (
            r"tool_input={'path': '.claude/memory'}, event_data=None",
            Some(true),
        ),
        (r"True, {'path': '.claude/memory'}", None),
        (r"{'canonical_file_path': '.claude/memory'}", None),
    ];
    for (args, expected) in cases {
        let source = format!("touches_claude_memory_path({args})");
        let actual = evaluate(&source).await;
        assert!(
            matches_outcome(&actual, expected),
            "{source}: expected {expected:?}, got {actual:?}"
        );
    }
}

#[tokio::test]
async fn ui_design_requires_markup_or_a_script_under_web() {
    let cases = [
        (
            r"{'canonical_file_path': 'project/src/components/Button.tsx'}, {}",
            Some(true),
        ),
        (
            r"{'canonical_file_path': 'web/src/lib/api.ts'}, {}",
            Some(true),
        ),
        (
            r"{'canonical_file_path': 'project/web/scripts/build.mjs'}, {}",
            Some(true),
        ),
        (
            r"{'canonical_file_paths': ['README.md', None, 'web/src/lib/api.ts']}, {}",
            Some(true),
        ),
        (
            r"{'canonical_file_paths': [None, 12, {'path': 'web/src/App.tsx'}]}, {}",
            Some(false),
        ),
        (
            r"{'canonical_file_paths': ['skills/synthetic/scripts/hook.mjs', 'project/eslint.config.js', 'project/README.md']}, {}",
            Some(false),
        ),
        (r"{}, {'file_path': 'ui/Widget.jsx'}", Some(true)),
        (r"{}, {'file_path': 'ui/Widget.vue'}", Some(true)),
        (r"{}, {'file_path': 'ui/Widget.svelte'}", Some(true)),
        (r"{}, {'file_path': 'ui/Widget.astro'}", Some(true)),
        (r"{}, {'file_path': 'styles/site.css'}", Some(true)),
        (r"{}, {'file_path': 'styles/site.scss'}", Some(true)),
        (r"{}, {'file_path': 'docs/demo.html'}", Some(true)),
        (
            r"{}, {'file_path': 'project\\web\\fixtures\\server.cjs'}",
            Some(true),
        ),
        (
            r"{}, {'file_path': 'project/web/scripts/run.js'}",
            Some(true),
        ),
        (
            r"{}, {'file_path': 'project/website/scripts/run.js'}",
            Some(false),
        ),
        (
            r"{}, {'file_path': 'project/Web/scripts/run.js'}",
            Some(false),
        ),
        (
            r"{}, {'file_path': 'project/web/scripts/run.JS'}",
            Some(false),
        ),
        (
            r"{}, {'file_path': 'project/web/../scripts/run.js'}",
            Some(true),
        ),
        (r"{}, {'file_path': 'project/src/../web.js'}", Some(false)),
        (r"{}, {'file_path': 'ui/Widget.tsx.bak'}", Some(false)),
        (r"{}, {'file_path': 'ui/Widget.TSX'}", Some(false)),
        (r"{}, {'changes': [{'path': 'ui/Widget.tsx'}]}", Some(true)),
        (
            r"{'canonical_file_paths': ('README.md',)}, {'file_paths': ('notes.txt', 'web/test.js')}",
            Some(true),
        ),
        (r"{}, {'path': ' web/scripts/run.js '}", Some(false)),
        (r"{}, {'file_path': ' web/scripts/run.js '}", Some(true)),
        (r"{}, {'pattern': 'styles/*.css'}", Some(true)),
        (r"None, {'file_path': 'project/script.ts'}", Some(false)),
        (
            r"tool_input=None, event_data={'canonical_file_path': 'web/app.ts'}",
            Some(true),
        ),
        (r"['web/app.ts'], {}", None),
        (r"{}", None),
    ];
    for (args, expected) in cases {
        let source = format!("touches_ui_design_path({args})");
        let actual = evaluate(&source).await;
        assert!(
            matches_outcome(&actual, expected),
            "{source}: expected {expected:?}, got {actual:?}"
        );
    }
}
