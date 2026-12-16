use std::time::Duration;

/// Answer deadline when bootstrap does not configure the daemon lease heartbeat.
pub const DEFAULT_LEASE_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn parse_timeout(map: &serde_yaml::Mapping) -> anyhow::Result<Duration> {
    const KEY: &str = "lease_heartbeat_timeout_seconds";
    let Some(value) = map.get(KEY) else {
        return Ok(DEFAULT_LEASE_HEARTBEAT_TIMEOUT);
    };
    let seconds = value
        .as_u64()
        .and_then(|seconds| u32::try_from(seconds).ok())
        .and_then(std::num::NonZeroU32::new)
        .ok_or_else(|| anyhow::anyhow!("{KEY} must be an integer from 1 to {}", u32::MAX))?;
    Ok(Duration::from_secs(u64::from(seconds.get())))
}
