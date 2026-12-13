use gobby_workflows::condition::helpers::is_helper;
use gobby_workflows::condition::value::{Value, py_eq};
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

async fn check(helper: &str, arguments: &str, expected: Option<Value>) {
    let source = format!("{helper}({arguments})");
    let condition = Condition::prepare(&source, &is_helper).expect("registered helper prepares");
    let actual = condition.evaluate(&mut ArgumentScope).await;
    let matched = match (&actual, &expected) {
        (Ok(value), Some(expected)) => py_eq(value, expected).expect("comparable values"),
        (Err(ConditionError::Deterministic(error)), None) => error.cause == Cause::Helper,
        _ => false,
    };
    assert!(matched, "{source}: expected {expected:?}, got {actual:?}");
}

// Expected values are the output of the Python helpers for these synthetic inputs.

#[tokio::test]
async fn claims_use_the_active_id_and_stringified_dictionary_keys() {
    for (arguments, expected) in [
        (r#"{}"#, Some(Value::Bool(false))),
        (
            r#"{'claimed_tasks': {'task-a': '#1'}, 'active_task_id': 'task-a'}"#,
            Some(Value::Bool(false)),
        ),
        (
            r#"{'claimed_tasks': {'task-a': '#1', 'task-b': '#2'}, 'active_task_id': 'task-b'}"#,
            Some(Value::Bool(false)),
        ),
        (
            r#"{'claimed_tasks': {'task-a': '#1'}, 'active_task_id': 'task-b'}"#,
            Some(Value::Bool(true)),
        ),
        (
            r#"{'claimed_tasks': {42: '#1'}, 'active_task_id': '42'}"#,
            Some(Value::Bool(false)),
        ),
        (
            r#"{'claimed_tasks': {42: '#1'}, 'active_task_id': 42}"#,
            Some(Value::Bool(true)),
        ),
        (
            r#"{'claimed_tasks': ['task-a'], 'active_task_id': 'task-a'}"#,
            Some(Value::Bool(false)),
        ),
        (r#"['not a mapping']"#, None),
        (
            r#"variables={'claimed_tasks': {'task-a': '#1'}, 'active_task_id': 'task-a'}"#,
            Some(Value::Bool(false)),
        ),
        (r#""#, None),
        (r#"None, None"#, None),
    ] {
        check("claims_without_edit_target", arguments, expected).await;
    }
}

#[tokio::test]
async fn single_skill_directives_match_python_text_and_errors() {
    for (arguments, expected) in [
        (r#"'sample-skill'"#, Some(Value::Str(concat!(
                    r#"Load and fully read the skill in its own outer tool result: call_tool("gobby-skills", "#,
                    r#""get_skill", {"name":"sample-skill"}). Then continue."#,
                ).into()))),
        (r#"'sample-skill:references/guide.md'"#, Some(Value::Str(concat!(
                    r#"Load and fully read the reference in its own outer tool result: "#,
                    r#"call_tool("gobby-skills", "get_skill", {"names":["sample-skill:references/guide.md"]}). "#,
                    r#"Follow page.next_cursor with only cursor until null; it is loaded once a page.completed "#,
                    r#"lists it. Then continue."#,
                ).into()))),
        (r#"'sample-skill:references/../guide.md'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid reference path in instruction requirement: "#,
                    r#"'sample-skill:references/../guide.md'. Correct the requirement before continuing."#,
                ).into()))),
        (r#"'Bad-Skill:references/guide.md'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid skill name in instruction requirement: "#,
                    r#"'Bad-Skill:references/guide.md'. Correct the requirement before continuing."#,
                ).into()))),
        (r#"'Bad-Skill'"#, Some(Value::Str(concat!(
                    r#"Load and fully read the skill in its own outer tool result: call_tool("gobby-skills", "#,
                    r#""get_skill", {"name":"Bad-Skill"}). Then continue."#,
                ).into()))),
        (r#"'Bad"É'"#, Some(Value::Str(concat!(
                    r#"Load and fully read the skill in its own outer tool result: call_tool("gobby-skills", "#,
                    r#""get_skill", {"name":"Bad\"\u00c9"}). Then continue."#,
                ).into()))),
        (r#"'Bad"É:references/guide.md'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid skill name in instruction requirement: "#,
                    r#"'Bad"É:references/guide.md'. Correct the requirement before continuing."#,
                ).into()))),
        (r#""Bad'É:references/guide.md""#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid skill name in instruction requirement: "#,
                    r#""Bad'É:references/guide.md". Correct the requirement before continuing."#,
                ).into()))),
        (r#"' sample-skill '"#, Some(Value::Str(concat!(
                    r#"Load and fully read the skill in its own outer tool result: call_tool("gobby-skills", "#,
                    r#""get_skill", {"name":" sample-skill "}). Then continue."#,
                ).into()))),
        (r#"' sample-skill :references/guide.md'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid skill name in instruction requirement: ' "#,
                    r#"sample-skill :references/guide.md'. Correct the requirement before continuing."#,
                ).into()))),
        (r#"'sample-skill:references/café.md'"#, Some(Value::Str(concat!(
                    r#"Load and fully read the reference in its own outer tool result: "#,
                    r#"call_tool("gobby-skills", "get_skill", "#,
                    r#"{"names":["sample-skill:references/caf\u00e9.md"]}). Follow page.next_cursor with only "#,
                    r#"cursor until null; it is loaded once a page.completed lists it. Then continue."#,
                ).into()))),
        (r#"42"#, None),
        (r#"['sample-skill']"#, Some(Value::Str(concat!(
                    r#"Load and fully read the skill in its own outer tool result: call_tool("gobby-skills", "#,
                    r#""get_skill", {"name":["sample-skill"]}). Then continue."#,
                ).into()))),
        (r#"[':']"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Instruction requirement must be a string. Correct the "#,
                    r#"requirement before continuing."#,
                ).into()))),
        (r#"name='sample-skill'"#, Some(Value::Str(concat!(
                    r#"Load and fully read the skill in its own outer tool result: call_tool("gobby-skills", "#,
                    r#""get_skill", {"name":"sample-skill"}). Then continue."#,
                ).into()))),
        (r#""#, None),
        (r#"None, None"#, None),
        (r#"['sample-skill', 'other-skill']"#, Some(Value::Str(concat!(
                    r#"Load and fully read the skill in its own outer tool result: call_tool("gobby-skills", "#,
                    r#""get_skill", {"name":["sample-skill", "other-skill"]}). Then continue."#,
                ).into()))),
        (r#"{'sample-skill': 1}"#, Some(Value::Str(concat!(
                    r#"Load and fully read the skill in its own outer tool result: call_tool("gobby-skills", "#,
                    r#""get_skill", {"name":{"sample-skill": 1}}). Then continue."#,
                ).into()))),
        (r#"b'sample-skill'"#, None),
        (r#"'sample-skill:references/guide.txt'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid reference path in instruction requirement: "#,
                    r#"'sample-skill:references/guide.txt'. Correct the requirement before continuing."#,
                ).into()))),
        (r#"'sample-skill:guide.md'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid reference path in instruction requirement: "#,
                    r#"'sample-skill:guide.md'. Correct the requirement before continuing."#,
                ).into()))),
        (r#"'sample-skill:references//guide.md'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid reference path in instruction requirement: "#,
                    r#"'sample-skill:references//guide.md'. Correct the requirement before continuing."#,
                ).into()))),
        (r#"'sample-skill:references/./guide.md'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid reference path in instruction requirement: "#,
                    r#"'sample-skill:references/./guide.md'. Correct the requirement before continuing."#,
                ).into()))),
        (r#"'sample-skill:references/back\\slash.md'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid reference path in instruction requirement: "#,
                    r#"'sample-skill:references/back\\slash.md'. Correct the requirement before continuing."#,
                ).into()))),
        (r#"'sample-skill:references/second:colon.md'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid reference path in instruction requirement: "#,
                    r#"'sample-skill:references/second:colon.md'. Correct the requirement before continuing."#,
                ).into()))),
        (r#"'sample-skill:references/per%cent.md'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid reference path in instruction requirement: "#,
                    r#"'sample-skill:references/per%cent.md'. Correct the requirement before continuing."#,
                ).into()))),
        (r#"'sample-skill:references/ques?tion.md'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid reference path in instruction requirement: "#,
                    r#"'sample-skill:references/ques?tion.md'. Correct the requirement before continuing."#,
                ).into()))),
        (r#"'sample-skill:references/ha#sh.md'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid reference path in instruction requirement: "#,
                    r#"'sample-skill:references/ha#sh.md'. Correct the requirement before continuing."#,
                ).into()))),
        (r#"'sample-skill:references/ascii space.md'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid reference path in instruction requirement: "#,
                    r#"'sample-skill:references/ascii space.md'. Correct the requirement before continuing."#,
                ).into()))),
        (r#"'sample-skill:references/unicode\xa0space.md'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid reference path in instruction requirement: "#,
                    r#"'sample-skill:references/unicode\xa0space.md'. Correct the requirement before "#,
                    r#"continuing."#,
                ).into()))),
        (r#"'sample--skill:references/guide.md'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid skill name in instruction requirement: "#,
                    r#"'sample--skill:references/guide.md'. Correct the requirement before continuing."#,
                ).into()))),
        (r#"'9sample-skill:references/guide.md'"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid skill name in instruction requirement: "#,
                    r#"'9sample-skill:references/guide.md'. Correct the requirement before continuing."#,
                ).into()))),
    ] {
        check("skill_fetch_directive", arguments, expected).await;
    }
}

#[tokio::test]
async fn batch_skill_directives_preserve_order_and_exact_text() {
    for (arguments, expected) in [
        (r#"[]"#, Some(Value::Str(r#""#.into()))),
        (r#"['sample-skill']"#, Some(Value::Str(concat!(
                    r#"Load and fully read the skill in its own outer tool result: call_tool("gobby-skills", "#,
                    r#""get_skill", {"name":"sample-skill"}). Then continue."#,
                ).into()))),
        (r#"['sample-skill', 'other-skill:references/guide.md']"#, Some(Value::Str(concat!(
                    r#"Load and fully read these instructions with one call, in its own outer tool result: "#,
                    r#"call_tool("gobby-skills", "get_skill", "#,
                    r#"{"names":["sample-skill","other-skill:references/guide.md"]}). Follow page.next_cursor "#,
                    r#"with only cursor until null; each is loaded once a page.completed lists it. Then "#,
                    r#"continue."#,
                ).into()))),
        (r#"[None, '', False, 0, [], {}, 'sample-skill', 'sample-skill']"#, Some(Value::Str(concat!(
                    r#"Load and fully read the skill in its own outer tool result: call_tool("gobby-skills", "#,
                    r#""get_skill", {"name":"sample-skill"}). Then continue."#,
                ).into()))),
        (r#"['Bad-Skill', 'sample-skill', 'other-skill:bad.md']"#, Some(Value::Str(concat!(
                    r#"Load and fully read these instructions with one call, in its own outer tool result: "#,
                    r#"call_tool("gobby-skills", "get_skill", {"names":["sample-skill"]}). Follow "#,
                    r#"page.next_cursor with only cursor until null; each is loaded once a page.completed "#,
                    r#"lists it. Then continue."#,
                    "\n",
                    r#"Invalid instruction requirement: Invalid skill name in instruction requirement: "#,
                    r#"'Bad-Skill'. Correct the requirement before continuing."#,
                    "\n",
                    r#"Invalid instruction requirement: Invalid reference path in instruction requirement: "#,
                    r#"'other-skill:bad.md'. Correct the requirement before continuing."#,
                ).into()))),
        (r#"['Bad-Skill', 'other-skill:bad.md']"#, Some(Value::Str(concat!(
                    r#"Invalid instruction requirement: Invalid skill name in instruction requirement: "#,
                    r#"'Bad-Skill'. Correct the requirement before continuing."#,
                    "\n",
                    r#"Invalid instruction requirement: Invalid reference path in instruction requirement: "#,
                    r#"'other-skill:bad.md'. Correct the requirement before continuing."#,
                ).into()))),
        (r#"['Bad-Skill']"#, Some(Value::Str(concat!(
                    r#"Load and fully read the skill in its own outer tool result: call_tool("gobby-skills", "#,
                    r#""get_skill", {"name":"Bad-Skill"}). Then continue."#,
                ).into()))),
        (r#"[42, 'sample-skill', 42.0]"#, Some(Value::Str(concat!(
                    r#"Load and fully read these instructions with one call, in its own outer tool result: "#,
                    r#"call_tool("gobby-skills", "get_skill", {"names":["sample-skill"]}). Follow "#,
                    r#"page.next_cursor with only cursor until null; each is loaded once a page.completed "#,
                    r#"lists it. Then continue."#,
                    "\n",
                    r#"Invalid instruction requirement: Instruction requirement must be a string. Correct the "#,
                    r#"requirement before continuing."#,
                ).into()))),
        (r#"'aba-'"#, Some(Value::Str(concat!(
                    r#"Load and fully read these instructions with one call, in its own outer tool result: "#,
                    r#"call_tool("gobby-skills", "get_skill", {"names":["a","b"]}). Follow page.next_cursor "#,
                    r#"with only cursor until null; each is loaded once a page.completed lists it. Then "#,
                    r#"continue."#,
                    "\n",
                    r#"Invalid instruction requirement: Invalid skill name in instruction requirement: '-'. "#,
                    r#"Correct the requirement before continuing."#,
                ).into()))),
        (r#"42"#, None),
        (r#"names=['sample-skill']"#, Some(Value::Str(concat!(
                    r#"Load and fully read the skill in its own outer tool result: call_tool("gobby-skills", "#,
                    r#""get_skill", {"name":"sample-skill"}). Then continue."#,
                ).into()))),
        (r#""#, None),
        (r#"None, None"#, None),
        (r#"[42]"#, None),
        (r#"['sample-skill:references/guide.md', 'other-skill:references/note.md']"#, Some(Value::Str(concat!(
                    r#"Load and fully read these instructions with one call, in its own outer tool result: "#,
                    r#"call_tool("gobby-skills", "get_skill", "#,
                    r#"{"names":["sample-skill:references/guide.md","other-skill:references/note.md"]}). "#,
                    r#"Follow page.next_cursor with only cursor until null; each is loaded once a "#,
                    r#"page.completed lists it. Then continue."#,
                ).into()))),
    ] {
        check("skill_fetch_batch_directive", arguments, expected).await;
    }
}
