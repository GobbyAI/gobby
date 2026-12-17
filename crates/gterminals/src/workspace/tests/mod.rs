mod arrangement;
mod fixture;
mod held_mcp;
mod lifecycle;
mod pane_io;
mod pane_labels;
mod pane_submit;
mod read_limits;
mod read_selection;
mod read_sweep;
mod rows;
mod snapshot;

use anyhow::Context;
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

use self::fixture::Fixture;

const HOME: &str = "a3110000-0000-4000-8000-000000000011";
const TAB: &str = "a3110000-0000-4000-8000-000000000012";
const FIRST: &str = "a3110000-0000-4000-8000-000000000013";
const SECOND: &str = "a3110000-0000-4000-8000-000000000014";
const THIRD: &str = "a3110000-0000-4000-8000-000000000015";
const DESTINATION: &str = "a3110000-0000-4000-8000-00000000001a";
const FOREIGN: &str = "a3110000-0000-4000-8000-00000000001b";
const PROJECT: &str = "00000000-0000-0000-0000-000000000e2e";
const LOCAL_MACHINE: &str = "21000000-0000-4000-8000-000000000002";
const SIBLING_TAB: &str = "a3110000-0000-4000-8000-00000000001c";
const SIBLING_PANE: &str = "a3110000-0000-4000-8000-00000000001d";

async fn invoke(
    pool: &Pool,
    local_machine: &str,
    op: &str,
    args: Value,
) -> Result<Value, (&'static str, String)> {
    use super::{layout::Axis, model::Error, repository};

    let local = local_machine.parse().unwrap();
    let id = |key: &str| args[key].as_str().unwrap().parse::<uuid::Uuid>().unwrap();
    let result: Result<Value, Error> = async {
        Ok(match op {
            "resolve_workspace" | "resolve_pane" => {
                let reference = args["ref"].as_str().unwrap();
                let target = repository::resolve(pool, local, reference)
                    .await?
                    .require_local(local)?;
                if op == "resolve_workspace" {
                    json!(target.into_workspace(reference)?)
                } else {
                    json!(target.into_pane(reference)?)
                }
            }
            "create" => {
                let (workspace, created) =
                    repository::create(pool, local, args["name"].as_str()).await?;
                json!({"workspace": workspace, "created": created})
            }
            "hints" => {
                let (workspace, tab) = repository::set_focus_hints(
                    pool,
                    id("workspace"),
                    None,
                    Some(id("tab")),
                    Some(id("pane")),
                )
                .await?;
                json!({"workspace": workspace, "tab": tab})
            }
            "select" => {
                let (workspace, tab) = repository::select(pool, id("workspace"), id("tab")).await?;
                json!({"workspace": workspace, "tab": tab})
            }
            "swap" => json!(repository::swap_panes(pool, id("first"), id("second"), None).await?),
            "add_tab" => json!(repository::create_tab(
                pool, id("workspace"), id("pane"), PROJECT.parse().unwrap(),
            ).await?),
            "reorder" => {
                let tabs = serde_json::from_value::<Vec<uuid::Uuid>>(args["tabs"].clone()).unwrap();
                json!(repository::reorder_tabs(pool, id("workspace"), &tabs).await?)
            }
            "move_tab" => json!(
                repository::move_tab(
                    pool,
                    id("tab"),
                    id("workspace"),
                    args["position"].as_i64().unwrap(),
                    None,
                )
                .await?
            ),
            "move_pane" => {
                let axis = Axis::try_from(args["axis"].as_str().unwrap())?;
                json!(
                    repository::move_pane(
                        pool,
                        id("pane"),
                        id("tab"),
                        Some(id("beside")),
                        axis,
                        None
                    )
                    .await?
                )
            }
            "remove_pane" => json!(repository::remove_pane(pool, id("pane"), None).await?),
            "close_tab" => {
                let panes = serde_json::from_value(args["expected_panes"].clone()).unwrap();
                json!(repository::close_tab(pool, id("tab"), Some(&panes)).await?)
            }
            _ => panic!("Unknown workspace test operation: {op}"),
        })
    }
    .await;
    result.map_err(|error| {
        if matches!(error, Error::Database(_) | Error::Encoding(_)) {
            eprintln!("{op}: {error:?}");
        }
        (error.code(), error.to_string())
    })
}

#[test]
fn workspace_python_repr_matches_quoting_and_escapes() {
    use super::model::python_repr;

    assert_eq!(python_repr("plain"), "'plain'");
    assert_eq!(python_repr("one'quote"), r#""one'quote""#);
    assert_eq!(python_repr("two'\"quotes\\"), r#"'two\'"quotes\\'"#);
    assert_eq!(python_repr("\n\r\t"), r"'\n\r\t'");
    assert_eq!(
        python_repr("\0\u{a0}\u{200d}\u{f0000}"),
        r"'\x00\xa0\u200d\U000f0000'"
    );
    assert_eq!(python_repr("e\u{301}"), "'e\u{301}'");
}

async fn observed(pool: &Pool, op: &str, args: Value) -> Value {
    let result = invoke(pool, LOCAL_MACHINE, op, args).await;
    assert!(result.is_ok(), "{op} failed: {result:?}");
    result.unwrap()
}

#[tokio::test]
async fn workspace_ref_and_layout_match_python() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let pool = &fixture.pool;

    for reference in [HOME, "21", "2:21", "synthetic-cli-workspace"] {
        let row = observed(pool, "resolve_workspace", json!({"ref": reference})).await;
        assert_eq!(row["id"], HOME, "{reference}");
        assert!(row.get("default_project_id").is_none(), "{reference}");
        assert_eq!(row.get("focused_tab_id"), Some(&Value::Null), "{reference}");
    }
    for reference in [FIRST, "2:21:1:1"] {
        let row = observed(pool, "resolve_pane", json!({"ref": reference})).await;
        assert_eq!(row["id"], FIRST, "{reference}");
        assert_eq!(row.get("label"), Some(&Value::Null), "{reference}");
        assert!(row.get("role").is_none(), "{reference}");
    }

    let created = observed(pool, "create", json!({})).await;
    let repeated = observed(pool, "create", json!({"name": " default "})).await;
    assert_eq!(created["workspace"]["name"], "default");
    assert_eq!(created["workspace"]["ref"], 0);
    assert_eq!(created["created"], true);
    assert_eq!(repeated["created"], false);
    assert_eq!(created["workspace"], repeated["workspace"]);

    let hinted = observed(
        pool,
        "hints",
        json!({"workspace": HOME, "tab": TAB, "pane": SECOND}),
    )
    .await;
    assert_eq!(hinted["workspace"]["focused_project_id"], Value::Null);
    assert_eq!(hinted["workspace"]["focused_tab_id"], TAB);
    assert_eq!(hinted["tab"]["focused_pane_id"], SECOND);
    let selected = observed(pool, "select", json!({"workspace": HOME, "tab": TAB})).await;
    assert_eq!(selected["workspace"]["focused_project_id"], PROJECT);
    assert_eq!(selected["tab"]["focused_pane_id"], SECOND);

    let swapped = observed(pool, "swap", json!({"first": FIRST, "second": SECOND})).await;
    assert_eq!(
        swapped["layout"],
        json!({
            "kind":"split", "axis":"vertical", "ratio":0.2,
            "children":[{"kind":"pane","pane_id":SECOND}, {"kind":"pane","pane_id":FIRST}]
        })
    );

    let added = observed(pool, "add_tab", json!({"workspace": HOME, "pane": THIRD})).await;
    let tab = added["tabs"][0]["id"].as_str().context("new tab id")?;
    assert_eq!(added["tabs"][0]["position"], 1);
    assert_eq!(added["tabs"][0]["ref"], 0);
    let reordered = observed(pool, "reorder", json!({"workspace":HOME, "tabs":[tab,TAB]})).await;
    assert_eq!(reordered["tabs"][0]["id"], tab);
    assert_eq!(reordered["tabs"][0]["position"], 0);
    assert_eq!(reordered["tabs"][1]["id"], TAB);
    assert_eq!(reordered["tabs"][1]["position"], 1);

    let clamped = observed(
        pool,
        "move_tab",
        json!({"tab":tab, "workspace":HOME, "position":-5}),
    )
    .await;
    assert_eq!(clamped["tabs"][0]["id"], tab);
    assert_eq!(clamped["tabs"][0]["position"], 0);
    let moved = observed(
        pool,
        "move_tab",
        json!({"tab":tab, "workspace":DESTINATION, "position":99}),
    )
    .await;
    assert_eq!(moved["tabs"][0]["workspace_id"], DESTINATION);
    assert_eq!(moved["tabs"][0]["position"], 0);
    let moved = observed(
        pool,
        "move_pane",
        json!({"pane":SECOND, "tab":tab, "beside":THIRD, "axis":"horizontal"}),
    )
    .await;
    assert_eq!(moved["panes"][0]["tab_id"], tab);
    assert_eq!(moved["panes"][0]["ref"], 1);
    assert_eq!(
        moved["tabs"][0]["layout"],
        json!({"kind":"pane","pane_id":FIRST})
    );
    assert_eq!(moved["tabs"][0]["focused_pane_id"], Value::Null);
    assert_eq!(
        moved["tabs"][1]["layout"],
        json!({
            "kind":"split", "axis":"horizontal", "ratio":0.5,
            "children":[{"kind":"pane","pane_id":THIRD}, {"kind":"pane","pane_id":SECOND}]
        })
    );
    let removed = observed(pool, "remove_pane", json!({"pane":FIRST})).await;
    assert_eq!(removed["removed_tabs"][0]["id"], TAB);
    assert_eq!(removed["removed_panes"][0]["id"], FIRST);

    let rows = fixture.snapshot().await?;
    assert_eq!(rows["tabs"][0]["id"], tab);
    assert_eq!(rows["tabs"].as_array().context("tab rows")?.len(), 1);
    let original = rows["workspaces"]
        .as_array()
        .context("workspace rows")?
        .iter()
        .find(|row| row["id"] == HOME)
        .context("original workspace preserved")?;
    assert_eq!(original["focused_tab_id"], Value::Null);
    Ok(())
}

#[tokio::test]
async fn workspace_layout_refusal_has_no_partial_delta() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let client = fixture.pool.get().await?;
    client
        .batch_execute(
            "WITH second_tab AS (
                 INSERT INTO workspace_tabs (id, workspace_id, ref, project_id, position, layout)
                 VALUES ('a3110000-0000-4000-8000-00000000001c',
                         'a3110000-0000-4000-8000-00000000001a', 0,
                         '00000000-0000-0000-0000-000000000e2e', 0,
                         '{\"kind\":\"pane\",\"pane_id\":\"a3110000-0000-4000-8000-00000000001d\"}')
                 RETURNING id
             )
             INSERT INTO workspace_panes (id, tab_id, ref, owns_terminal)
             SELECT 'a3110000-0000-4000-8000-00000000001d', id, 0, false FROM second_tab",
        )
        .await?;
    drop(client);
    let baseline = fixture.snapshot().await?;
    let pool = &fixture.pool;

    let cases = [
        (
            "resolve_pane",
            json!({"ref": TAB}),
            "invalid_ref",
            format!("'{TAB}' does not name a pane"),
        ),
        (
            "resolve_pane",
            json!({"ref": "2:21:1:999"}),
            "not_found",
            "Pane '2:21:1:999' not found".into(),
        ),
        (
            "resolve_workspace",
            json!({"ref": FOREIGN}),
            "invalid_op",
            "Workspace ops on node 3 (other-node) run on that node".into(),
        ),
        (
            "resolve_workspace",
            json!({"ref": " 2:bad's "}),
            "invalid_ref",
            r#"Malformed workspace ref "2:bad's""#.into(),
        ),
        (
            "move_pane",
            json!({"pane":FIRST, "tab":TAB, "beside":SECOND, "axis":"diagonal"}),
            "invalid_op",
            "Split axis must be horizontal or vertical, not 'diagonal'".into(),
        ),
        (
            "move_pane",
            json!({"pane":FIRST, "tab":SIBLING_TAB, "beside":THIRD, "axis":"horizontal"}),
            "not_found",
            format!("Pane {THIRD} is not in the target tab"),
        ),
        (
            "reorder",
            json!({"workspace":HOME, "tabs":[TAB,TAB]}),
            "invalid_op",
            "Tab order names a tab more than once".into(),
        ),
        (
            "reorder",
            json!({"workspace":HOME, "tabs":[]}),
            "busy",
            "Tabs changed since the order was read; retry".into(),
        ),
        (
            "swap",
            json!({"first":FIRST, "second":SIBLING_PANE}),
            "invalid_op",
            "Only panes in the same tab can swap".into(),
        ),
        (
            "move_pane",
            json!({"pane":FIRST, "tab":TAB, "beside":FIRST, "axis":"horizontal"}),
            "invalid_op",
            "A pane cannot move beside itself".into(),
        ),
        (
            "hints",
            json!({"workspace":DESTINATION, "tab":TAB, "pane":SECOND}),
            "invalid_op",
            "Focus hints name a tab or pane outside the workspace".into(),
        ),
        (
            "close_tab",
            json!({"tab":TAB, "expected_panes":{}}),
            "busy",
            "Panes changed since they were read; retry".into(),
        ),
    ];
    for (op, args, code, reason) in cases {
        assert_eq!(
            invoke(pool, LOCAL_MACHINE, op, args).await,
            Err((code, reason)),
            "{op}"
        );
        assert_eq!(
            fixture.snapshot().await?,
            baseline,
            "partial delta after {op}"
        );
    }
    Ok(())
}
