use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

mod job_tree;
mod store;

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, PartialEq, Eq)]
struct BackgroundReceipt {
    job_id: Option<String>,
    output_path: Option<PathBuf>,
}

fn background_receipt(_data: &Map<String, Value>) -> Option<BackgroundReceipt> {
    None
}

fn execution_id<'a>(
    _data: &'a Map<String, Value>,
    _request_id: Option<&'a str>,
) -> Option<&'a str> {
    None
}

fn select_checkout<'a>(
    _mutation_roots: &[Option<&'a Path>],
    _literal_root: Option<&'a Path>,
    _cwd_root: Option<&'a Path>,
) -> Option<&'a Path> {
    None
}
