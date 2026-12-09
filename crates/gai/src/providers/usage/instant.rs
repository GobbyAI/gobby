//! UTC instants at microsecond precision for the Python capacity storage boundary.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// One UTC instant, in microseconds since the Unix epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Instant(i64);

impl Instant {
    pub const fn from_micros(micros: i64) -> Self {
        Self(micros)
    }

    pub const fn micros(self) -> i64 {
        self.0
    }

    /// The wall clock now. A clock before the epoch reads as the epoch.
    pub fn now() -> Self {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self(i64::try_from(since.as_micros()).unwrap_or(i64::MAX))
    }

    /// The instant one microsecond later: Python's `_REVISION_STEP`.
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    /// Microseconds from `earlier` to `self`.
    pub const fn since(self, earlier: Self) -> i64 {
        self.0.saturating_sub(earlier.0)
    }

    /// Read the extended ISO timestamps produced by Python and provider reports.
    /// Legacy naive timestamps are UTC; comma fractions and a space separator are
    /// accepted by Python. The calendar, offset and fractional parsing use `time`.
    pub fn parse(text: &str) -> Option<Self> {
        let (date, tail) = text.split_at_checked(10)?;
        if date.starts_with("0000") {
            return None;
        }
        let clock_and_zone = match tail.as_bytes().first() {
            None => "00:00:00",
            Some(b'T' | b' ') => tail.get(1..)?,
            _ => return None,
        };
        let zone_start = clock_and_zone
            .find(['Z', '+', '-'])
            .unwrap_or(clock_and_zone.len());
        let (clock, zone) = clock_and_zone.split_at(zone_start);
        let clock = clock.replace(',', ".");
        let clock = if clock.len() == 5 {
            format!("{clock}:00")
        } else {
            clock
        };
        // RFC 3339 permits leap seconds; Python datetime does not.
        if clock.get(6..8) == Some("60") {
            return None;
        }
        let zone = if zone.is_empty() { "+00:00" } else { zone };
        let normalized = format!("{date}T{clock}{zone}");
        let parsed = OffsetDateTime::parse(&normalized, &Rfc3339).ok()?;
        let micros = parsed.unix_timestamp_nanos().div_euclid(1_000);
        Some(Self(i64::try_from(micros).ok()?))
    }
}

/// Python's UTC isoformat uses six fractional digits only when microseconds are nonzero.
impl fmt::Display for Instant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let utc = OffsetDateTime::from_unix_timestamp_nanos(i128::from(self.0) * 1_000)
            .map_err(|_| fmt::Error)?;
        write!(
            f,
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            utc.year(),
            u8::from(utc.month()),
            utc.day(),
            utc.hour(),
            utc.minute(),
            utc.second()
        )?;
        let micros = utc.microsecond();
        if micros != 0 {
            write!(f, ".{micros:06}")?;
        }
        f.write_str("+00:00")
    }
}
