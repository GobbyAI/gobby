//! `classifier::shlex` matches CPython's `shlex.split`, `shlex.join` and `shlex.quote` for
//! every vector `tests/config/generate_shlex_vectors.py` recorded.

use anyhow::{Context, Result, ensure};
use gobby_runtime::classifier::shlex::{join, quote, split};
use serde::Deserialize;

const VECTORS: &str = include_str!("fixtures/shlex_vectors.json");

#[derive(Deserialize)]
struct Vectors {
    split: Vec<SplitCase>,
    quote: Vec<QuoteCase>,
    join: Vec<JoinCase>,
}

#[derive(Deserialize)]
struct SplitCase {
    input: String,
    tokens: Option<Vec<String>>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct QuoteCase {
    input: String,
    quoted: String,
}

#[derive(Deserialize)]
struct JoinCase {
    args: Vec<String>,
    joined: String,
}

fn vectors() -> Result<Vectors> {
    let vectors: Vectors = serde_json::from_str(VECTORS).context("shlex vectors must parse")?;
    ensure!(
        !vectors.split.is_empty() && !vectors.quote.is_empty() && !vectors.join.is_empty(),
        "shlex vectors must be generated from Python"
    );
    Ok(vectors)
}

fn split_outcome(text: &str) -> Result<Vec<String>, String> {
    split(text).map_err(|error| error.to_string())
}

#[test]
fn split_matches_cpython_vectors() -> Result<()> {
    let vectors = vectors()?;
    let refusals = vectors
        .split
        .iter()
        .filter(|case| case.error.is_some())
        .count();
    ensure!(
        refusals > 0,
        "the split vectors must include CPython refusals"
    );
    for case in &vectors.split {
        let expected = match (&case.tokens, &case.error) {
            (Some(tokens), None) => Ok(tokens.clone()),
            (None, Some(error)) => Err(error.clone()),
            _ => anyhow::bail!("split vector {:?} needs tokens or error", case.input),
        };
        assert_eq!(
            split_outcome(&case.input),
            expected,
            "split vector {:?}",
            case.input
        );
    }
    Ok(())
}

#[test]
fn join_quote_round_trip() -> Result<()> {
    let vectors = vectors()?;
    for case in &vectors.quote {
        let quoted = quote(&case.input);
        assert_eq!(quoted, case.quoted, "quote vector {:?}", case.input);
        assert_eq!(
            split_outcome(&quoted),
            Ok(vec![case.input.clone()]),
            "quoted {:?} splits back to its input",
            case.input
        );
    }
    for case in &vectors.join {
        let joined = join(&case.args);
        assert_eq!(joined, case.joined, "join vector {:?}", case.args);
        assert_eq!(
            split_outcome(&joined),
            Ok(case.args.clone()),
            "joined {:?} splits back to its args",
            case.args
        );
    }
    Ok(())
}
