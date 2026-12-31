use gobby_workflows::condition::helpers::is_helper;
use gobby_workflows::condition::value::Value;
use gobby_workflows::condition::{Args, Condition, HelperFuture, Scope};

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

async fn assert_predicate(helper: &str, cases: &[(&str, bool)]) {
    for &(arguments, expected) in cases {
        let source = format!("{helper}({arguments})");
        let condition =
            Condition::prepare(&source, &is_helper).expect("registered helper prepares");
        let actual = condition.evaluate(&mut ArgumentScope).await;
        assert!(
            matches!(&actual, Ok(Value::Bool(answer)) if *answer == expected),
            "{source}: expected {expected}, got {actual:?}"
        );
    }
}

#[tokio::test]
async fn review_consumption_recognizes_git_subcommands() {
    assert_predicate(
        "shell_command_consumes_code_review",
        &[
            ("'git -C checkout commit'", true),
            ("'git status; git merge topic'", true),
            ("'git rebase --abort'", true),
            ("command='git diff --cached'", false),
            ("None", false),
            (r#"'git commit -m "sample message"'"#, true),
            ("'git commit --amend'", true),
            ("'git merge --no-ff topic'", true),
            ("'git cherry-pick abc1234'", true),
            ("'git revert --no-edit abc1234'", true),
            ("'git rebase base-tag'", true),
            ("'git rebase --continue'", true),
            ("'git rebase --quit'", true),
            ("'git -C checkout commit -m x'", true),
            ("'git --git-dir=checkout/.git commit -m x'", true),
            ("'git --no-pager merge topic'", true),
            ("'cd checkout && git commit -m x'", true),
            ("'GIT_AUTHOR_NAME=x git commit -m y'", true),
            ("'A=1 B=2 git commit -m x'", true),
            ("'sudo git commit -m x'", true),
            ("'sudo A=1 command git commit -m x'", true),
            ("'git --work-tree=checkout -p commit -m x'", true),
            ("'git merge --abort'", true),
            ("'if true; then git commit -m x; fi'", true),
            ("'git -c user.name=x commit -m y'", true),
            (r#"'git commit -m "--abort"'"#, true),
            ("''", false),
            ("'git log --oneline'", false),
            ("'git status --short'", false),
            ("'git merge-base HEAD topic'", false),
            ("'git commit-graph write'", false),
            ("'git mergetool'", false),
            (r#"'echo "git commit -m x"'"#, false),
            ("'gitx commit -m x'", false),
            ("'git --unknown commit -m x'", false),
            ("'git'", false),
            ("'git -C checkout'", false),
        ],
    )
    .await;
}

/// `rtk [options] git …` runs Git. Python does not read it; operator decision, #27661.
#[tokio::test]
async fn review_consumption_recognizes_git_through_rtk() {
    assert_predicate(
        "shell_command_consumes_code_review",
        &[
            ("'rtk git commit -m x'", true),
            ("'/opt/tools/rtk git merge topic'", true),
            ("'rtk -vv --skip-env git rebase topic'", true),
            ("'cd checkout && A=1 rtk git -C other revert abc1234'", true),
            ("'rtk --unknown git commit'", true),
            ("'rtk --unknown git status git commit -m x'", true),
            ("'rtk --unknown git status git log'", false),
            ("'rtk git status --short'", false),
            ("'rtk grep git commit'", false),
        ],
    )
    .await;
}

#[tokio::test]
async fn ocr_review_recognizes_rule_and_excludes_preview() {
    assert_predicate(
        "shell_command_runs_ocr_review",
        &[
            ("'ocr delegate rule source.rs'", true),
            ("command='uv run ocr delegate rule source.rs'", true),
            ("'ocr delegate preview'", false),
            ("'  '", false),
            ("42", false),
            ("'ocr delegate rule --format json src/a.py'", true),
            ("'ocr delegate rule src/a.py src/b.py'", true),
            (
                "'cd checkout && ./bin/ocr delegate rule --format json src/a.py'",
                true,
            ),
            (
                "'OCR_LOG=debug ocr delegate rule --format json src/a.py'",
                true,
            ),
            ("'sudo ocr delegate rule src/a.py'", true),
            ("'ocr --format json delegate rule src/a.py'", true),
            ("'uv run ocr delegate rule --format json src/a.py'", true),
            (
                "'cd checkout && uv run ocr delegate rule --format json src/a.py'",
                true,
            ),
            (
                "'uv run --project checkout --with sample ocr delegate rule src/a.py'",
                true,
            ),
            ("'uv run -- ocr delegate rule src/a.py'", true),
            ("'uv run --with=sample ocr delegate rule a.rs'", true),
            ("'uv run --frozen ocr delegate rule a.rs'", true),
            ("'sudo A=1 uv run ocr delegate rule a.rs'", true),
            ("'command ocr delegate rule a.rs'", true),
            ("''", false),
            ("None", false),
            ("'ocr delegate preview --format json'", false),
            ("'ocr delegate'", false),
            ("'ocr --version'", false),
            (r#"'echo "ocr delegate rule src/a.py"'"#, false),
            (r#"'python3 -c "print(\'ocr delegate rule\')"'"#, false),
            ("'ocrx delegate rule src/a.py'", false),
            ("'uv run ocr delegate preview --format json'", false),
            ("'uv run echo ocr delegate rule src/a.py'", false),
            (
                r#""uv run --with ocr python -c 'ocr delegate rule'""#,
                false,
            ),
            ("'ocr rule delegate a.rs'", false),
        ],
    )
    .await;
}

#[tokio::test]
async fn gcode_invocation_recognizes_the_executable() {
    assert_predicate(
        "shell_command_invokes_gcode",
        &[
            ("'./bin/gcode outline source.rs'", true),
            ("command='MODE=test gcode outline source.rs'", true),
            ("'A=1 B=2 gcode outline a.rs'", true),
            ("'pwd && gcode --help'", true),
            ("'echo gcode'", false),
            ("False", false),
            (r#"'gcode grep "pattern" src -m 50'"#, true),
            (r#"'gcode search "query" | python3 -c "print(1)"'"#, true),
            ("'cd checkout && ./bin/gcode outline src/app.py'", true),
            (r#"'GCODE_LOG=debug gcode search-content "query"'"#, true),
            ("''", false),
            ("None", false),
            ("'rg gcode src'", false),
            (r#"'python3 -c "print(\'gcode\')"'"#, false),
            ("'gcodex search query'", false),
            ("'sudo gcode outline a.rs'", false),
        ],
    )
    .await;
}

#[tokio::test]
async fn review_consumption_keeps_command_after_targetless_redirection() {
    // Python drops the command after this redirection and answers false.
    let condition = Condition::prepare(
        r"shell_command_consumes_code_review('echo x >\ngit commit -m y')",
        &is_helper,
    )
    .expect("registered helper prepares");
    let actual = condition.evaluate(&mut ArgumentScope).await;
    assert!(matches!(&actual, Ok(Value::Bool(true))), "{actual:?}");
}
