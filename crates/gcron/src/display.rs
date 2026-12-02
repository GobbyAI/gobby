use std::collections::BTreeMap;

pub fn default_cron_display_name(
    _name: &str,
    _project_names: &BTreeMap<String, String>,
) -> Option<String> {
    None
}

pub fn effective_cron_display_name(
    name: &str,
    _stored: Option<&str>,
    _project_names: &BTreeMap<String, String>,
) -> String {
    name.to_owned()
}
