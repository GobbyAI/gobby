fn canonical_tool_name(name: &str) -> Option<String> {
    Some(name.to_owned())
}

#[cfg(test)]
mod tests;
