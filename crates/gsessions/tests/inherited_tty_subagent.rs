use anyhow::{Result, ensure};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::inherited_tty_subagent::{InheritedTtyCount, count_inherited_tty_subagent};
use serde_json::{Value, json};

mod support;
use support::{SESSION, with_session};

async fn store(pool: &Pool, variables: Value) -> Result<()> {
    let client = pool.get().await?;
    client
        .execute(
            "UPDATE session_variables SET variables = $1 WHERE session_id = $2",
            &[&variables, &SESSION],
        )
        .await?;
    Ok(())
}

async fn stored(pool: &Pool) -> Result<Option<Value>> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            &[&SESSION],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

/// The outcome (when it succeeded) with the stored counter and flag.
type Observed = (Option<InheritedTtyCount>, Value, Value);

/// Store `variables`, count once, and return the outcome with the stored counter and flag.
async fn count_from(pool: &Pool, variables: Value) -> Result<Observed> {
    store(pool, variables).await?;
    let outcome = count_inherited_tty_subagent(pool, SESSION, None).await.ok();
    let after = stored(pool).await?.unwrap_or(Value::Null);
    Ok((
        outcome,
        after["subagent_count"].clone(),
        after["is_subagent"].clone(),
    ))
}

const COUNTED_ONE: InheritedTtyCount = InheritedTtyCount::Counted {
    subagent_count: 1,
    is_subagent: true,
};

#[test]
fn a_session_without_a_variables_row_counts_its_first_inherited_subagent() -> Result<()> {
    with_session("active", async |pool| {
        let client = pool.get().await?;
        client
            .execute(
                "DELETE FROM session_variables WHERE session_id = $1",
                &[&SESSION],
            )
            .await?;
        let outcome = count_inherited_tty_subagent(&pool, SESSION, None)
            .await
            .ok();
        assert_eq!(outcome, Some(COUNTED_ONE));
        let after = stored(&pool).await?.unwrap_or(Value::Null);
        assert_eq!(after["subagent_count"], json!(1));
        assert_eq!(after["is_subagent"], json!(true));
        Ok(())
    })
}

#[test]
fn a_zero_count_becomes_one() -> Result<()> {
    with_session("active", async |pool| {
        let got = count_from(&pool, json!({"subagent_count": 0, "is_subagent": false})).await?;
        assert_eq!(got, (Some(COUNTED_ONE), json!(1), json!(true)));
        Ok(())
    })
}

#[test]
fn a_positive_count_is_already_active_and_unchanged() -> Result<()> {
    with_session("active", async |pool| {
        let got = count_from(&pool, json!({"subagent_count": 2})).await?;
        assert_eq!(
            got,
            (
                Some(InheritedTtyCount::AlreadyActive),
                json!(2),
                Value::Null
            )
        );
        Ok(())
    })
}

#[test]
fn a_true_flag_with_a_zero_count_is_already_active() -> Result<()> {
    with_session("active", async |pool| {
        let got = count_from(&pool, json!({"subagent_count": 0, "is_subagent": true})).await?;
        assert_eq!(
            got,
            (
                Some(InheritedTtyCount::AlreadyActive),
                json!(0),
                json!(true)
            )
        );
        Ok(())
    })
}

#[test]
fn a_truthy_non_bool_flag_is_already_active() -> Result<()> {
    with_session("active", async |pool| {
        let got = count_from(&pool, json!({"is_subagent": "x"})).await?;
        assert_eq!(
            got,
            (
                Some(InheritedTtyCount::AlreadyActive),
                Value::Null,
                json!("x")
            )
        );
        Ok(())
    })
}

#[test]
fn a_falsy_flag_and_null_count_do_not_block_the_count() -> Result<()> {
    with_session("active", async |pool| {
        let got = count_from(&pool, json!({"subagent_count": null, "is_subagent": ""})).await?;
        assert_eq!(got, (Some(COUNTED_ONE), json!(1), json!(true)));
        Ok(())
    })
}

#[test]
fn a_numeric_string_count_is_already_active() -> Result<()> {
    with_session("active", async |pool| {
        let got = count_from(&pool, json!({"subagent_count": "2"})).await?;
        assert_eq!(
            got,
            (
                Some(InheritedTtyCount::AlreadyActive),
                json!("2"),
                Value::Null
            )
        );
        Ok(())
    })
}

#[test]
fn a_padded_signed_string_count_is_already_active() -> Result<()> {
    with_session("active", async |pool| {
        let got = count_from(&pool, json!({"subagent_count": " +2 "})).await?;
        assert_eq!(
            got,
            (
                Some(InheritedTtyCount::AlreadyActive),
                json!(" +2 "),
                Value::Null
            )
        );
        Ok(())
    })
}

#[test]
fn an_uncoercible_string_count_is_replaced_by_one() -> Result<()> {
    with_session("active", async |pool| {
        let got = count_from(&pool, json!({"subagent_count": "abc"})).await?;
        assert_eq!(got, (Some(COUNTED_ONE), json!(1), json!(true)));
        Ok(())
    })
}

#[test]
fn a_fractional_count_of_at_least_one_is_already_active() -> Result<()> {
    with_session("active", async |pool| {
        let got = count_from(&pool, json!({"subagent_count": 1.5})).await?;
        assert_eq!(
            got,
            (
                Some(InheritedTtyCount::AlreadyActive),
                json!(1.5),
                Value::Null
            )
        );
        Ok(())
    })
}

#[test]
fn a_fractional_count_below_one_is_replaced_by_one() -> Result<()> {
    with_session("active", async |pool| {
        let got = count_from(&pool, json!({"subagent_count": 0.5})).await?;
        assert_eq!(got, (Some(COUNTED_ONE), json!(1), json!(true)));
        Ok(())
    })
}

#[test]
fn a_true_count_is_already_active() -> Result<()> {
    with_session("active", async |pool| {
        let got = count_from(&pool, json!({"subagent_count": true})).await?;
        assert_eq!(
            got,
            (
                Some(InheritedTtyCount::AlreadyActive),
                json!(true),
                Value::Null
            )
        );
        Ok(())
    })
}

#[test]
fn a_negative_count_clamps_to_zero_and_clears_the_flag() -> Result<()> {
    with_session("active", async |pool| {
        let got = count_from(&pool, json!({"subagent_count": -5, "is_subagent": false})).await?;
        let cleared = InheritedTtyCount::Counted {
            subagent_count: 0,
            is_subagent: false,
        };
        assert_eq!(got, (Some(cleared), json!(0), json!(false)));
        Ok(())
    })
}

#[test]
fn unrelated_variables_survive_the_count() -> Result<()> {
    with_session("active", async |pool| {
        let got = count_from(&pool, json!({"subagent_count": 0, "kept": {"a": [1]}})).await?;
        assert_eq!(got, (Some(COUNTED_ONE), json!(1), json!(true)));
        let after = stored(&pool).await?.unwrap_or(Value::Null);
        ensure!(
            after["kept"] == json!({"a": [1]}),
            "unrelated key changed: {after}"
        );
        Ok(())
    })
}
