use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use tokenizers::models::bpe::{BPE, Merges, Vocab};
use tokenizers::pre_tokenizers::byte_level::ByteLevel;
use tokenizers::{AddedToken, Tokenizer};

use crate::files::{MAX_TEXT_BYTES, read_model_asset};

#[derive(Deserialize)]
struct Token {
    content: String,
    lstrip: bool,
    rstrip: bool,
    normalized: bool,
    single_word: bool,
    special: bool,
}

#[derive(Deserialize)]
struct Config {
    added_tokens_decoder: BTreeMap<u32, Token>,
}

/// Load the exact Base tokenizer using Crane's local Hugging Face BPE path.
pub(crate) fn load(dir: &Path) -> Result<Tokenizer> {
    let vocab = read_model_asset(
        &dir.join("vocab.json"),
        4 * 1024 * 1024,
        "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910",
    )?;
    let vocab: Vocab = serde_json::from_slice(&vocab)?;
    let merges = read_model_asset(
        &dir.join("merges.txt"),
        4 * 1024 * 1024,
        "599bab54075088774b1733fde865d5bd747cbcc7a547c5bc12610e874e26f5e3",
    )?;
    let merges: Merges = std::str::from_utf8(&merges)?
        .lines()
        .filter(|line| !line.starts_with("#version"))
        .map(|line| {
            let (left, right) = line.split_once(' ').context("invalid BPE merge")?;
            Ok((left.to_owned(), right.to_owned()))
        })
        .collect::<Result<_>>()?;
    let config = read_model_asset(
        &dir.join("tokenizer_config.json"),
        64 * 1024,
        "dc3c31c3bdaedd5016382bb3cbe07323026775ad51f5a4fb564505992ae4a670",
    )?;
    let config: Config = serde_json::from_slice(&config)?;
    let bpe = BPE::builder()
        .vocab_and_merges(vocab, merges)
        .build()
        .map_err(anyhow::Error::msg)?;
    let mut tokenizer = Tokenizer::new(bpe);
    tokenizer.with_pre_tokenizer(Some(ByteLevel::default()));
    let tokens: Vec<_> = config
        .added_tokens_decoder
        .into_values()
        .map(|token| {
            AddedToken::from(token.content, token.special)
                .lstrip(token.lstrip)
                .rstrip(token.rstrip)
                .normalized(token.normalized)
                .single_word(token.single_word)
        })
        .collect();
    tokenizer
        .add_special_tokens(tokens)
        .map_err(anyhow::Error::msg)?;
    Ok(tokenizer)
}

pub(crate) fn encode(tokenizer: &Tokenizer, text: &str) -> Result<Vec<u32>> {
    let text = text.trim();
    ensure!(
        !text.is_empty() && text.len() <= MAX_TEXT_BYTES,
        "text exceeds admission limits"
    );
    let encoding = tokenizer.encode(text, false).map_err(anyhow::Error::msg)?;
    let ids = encoding.get_ids();
    ensure!(!ids.is_empty() && ids.len() <= 512, "too many text tokens");
    Ok(ids.to_vec())
}
