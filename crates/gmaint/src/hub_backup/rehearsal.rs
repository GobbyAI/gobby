use std::{io, path::Path};

use serde_json::Value;

pub struct RehearsalOptions<'a> {
    pub path: Option<&'a Path>,
    pub home: &'a Path,
    pub operator_home: &'a Path,
    pub test_protect: bool,
    pub require_running: bool,
    pub database_url: Option<&'a str>,
}

pub struct RehearsalProfile;

pub trait RehearsalProbe {
    fn inspect(&self, kind: &str, identity: &str) -> io::Result<Value>;
    fn volume_users(&self, volume: &str) -> io::Result<Vec<String>>;
    fn postgres_system_identifier(&self, database_url: &str) -> io::Result<String>;
    fn pid_is_live(&self, pid: u32) -> io::Result<bool>;
}

pub fn load_rehearsal_profile(
    _options: &RehearsalOptions<'_>,
    _probe: &impl RehearsalProbe,
) -> io::Result<Option<RehearsalProfile>> {
    Err(io::Error::other("rehearsal validation is not implemented"))
}
