//! The machine's local timezone as a chrono `TimeZone`, without `chrono::Local`.
//!
//! `chrono::Local` needs chrono's `clock` feature, whose `iana-time-zone`
//! links CoreFoundation on macOS and so cannot be cross-linked without an
//! Apple SDK. chrono keeps its date arithmetic (default features off, only
//! `std`, `now`, `serde`); the zone itself is read by jiff, which resolves it
//! in pure Rust: `TZ` first (IANA name, TZif path or POSIX rule), then
//! `/etc/localtime` on Unix including macOS, and the Windows time-zone API
//! through `windows-link` (no import library, no framework).
//! `tz-rs` was the alternative; it reads `TZ` and `/etc/localtime` but has no
//! Windows path.
//!
//! Invariants:
//! - The zone is resolved once per process, at first use. A failure to read
//!   it logs one error naming the source (the CLI hides warnings by default)
//!   and the process then runs in UTC.
//! - Callers keep taking a generic `TimeZone` so tests pass `FixedOffset`;
//!   only the three display and parse entry points name `LocalZone`.
//! - A gap (spring-forward) local time has no offset (`LocalResult::None`),
//!   a fold has two, exactly as `chrono::Local` reports them.
//! - Instants outside jiff's year range (-9999..=9999) get offset 0.

use chrono::{FixedOffset, LocalResult, NaiveDate, NaiveDateTime, TimeZone};
use jiff::Timestamp;
use jiff::civil::DateTime as CivilDateTime;
use jiff::tz::{AmbiguousOffset, Offset, TimeZone as JiffZone};
use std::sync::OnceLock;
use tracing::error;

#[derive(Clone)]
pub struct LocalZone {
    zone: JiffZone,
}

impl LocalZone {
    pub fn local() -> Self {
        static ZONE: OnceLock<JiffZone> = OnceLock::new();
        let zone = ZONE.get_or_init(|| match JiffZone::try_system() {
            Ok(zone) => zone,
            Err(err) => {
                error!(
                    "cannot read the local timezone from {}, using UTC: {err:#}",
                    zone_source()
                );
                JiffZone::UTC
            }
        });
        Self { zone: zone.clone() }
    }

    #[cfg(test)]
    fn named(name: &str) -> Result<Self, jiff::Error> {
        Ok(Self {
            zone: JiffZone::get(name)?,
        })
    }
}

/// What `try_system` consulted, for the warning.
fn zone_source() -> String {
    match std::env::var_os("TZ") {
        Some(tz) => format!("TZ={tz:?}"),
        None if cfg!(unix) => "/etc/localtime".to_string(),
        None => "the Windows time-zone API".to_string(),
    }
}

fn fixed(offset: Offset) -> FixedOffset {
    // jiff offsets are within +-25:59:59, chrono accepts up to +-24h less a second.
    FixedOffset::east_opt(offset.seconds()).unwrap_or_else(|| FixedOffset::east_opt(0).unwrap())
}

fn civil(local: &NaiveDateTime) -> Option<CivilDateTime> {
    use chrono::{Datelike, Timelike};
    CivilDateTime::new(
        i16::try_from(local.year()).ok()?,
        local.month() as i8,
        local.day() as i8,
        local.hour() as i8,
        local.minute() as i8,
        local.second() as i8,
        local.nanosecond() as i32,
    )
    .ok()
}

impl TimeZone for LocalZone {
    type Offset = FixedOffset;

    fn from_offset(_offset: &FixedOffset) -> Self {
        Self::local()
    }

    fn offset_from_local_date(&self, local: &NaiveDate) -> LocalResult<FixedOffset> {
        self.offset_from_local_datetime(&local.and_time(chrono::NaiveTime::MIN))
    }

    fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<FixedOffset> {
        let Some(civil) = civil(local) else {
            return LocalResult::None;
        };
        match self
            .zone
            .to_ambiguous_timestamp(civil)
            .offset()
        {
            AmbiguousOffset::Unambiguous { offset } => LocalResult::Single(fixed(offset)),
            AmbiguousOffset::Fold { before, after } => {
                LocalResult::Ambiguous(fixed(before), fixed(after))
            }
            AmbiguousOffset::Gap { .. } => LocalResult::None,
        }
    }

    fn offset_from_utc_date(&self, utc: &NaiveDate) -> FixedOffset {
        self.offset_from_utc_datetime(&utc.and_time(chrono::NaiveTime::MIN))
    }

    fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
        match Timestamp::from_second(
            utc.and_utc()
                .timestamp(),
        ) {
            Ok(ts) => fixed(
                self.zone
                    .to_offset(ts),
            ),
            Err(_) => FixedOffset::east_opt(0).unwrap(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    fn montreal() -> Option<LocalZone> {
        match LocalZone::named("America/Montreal") {
            Ok(zone) => Some(zone),
            Err(err) => {
                eprintln!("skipped: system tzdata has no America/Montreal: {err}");
                None
            }
        }
    }

    fn offset_at(zone: &LocalZone, instant: &str) -> i32 {
        let utc: DateTime<Utc> = instant
            .parse()
            .unwrap();
        utc.with_timezone(zone)
            .offset()
            .local_minus_utc()
    }

    #[test]
    fn offset_follows_dst_across_the_boundary() {
        let Some(zone) = montreal() else { return };
        // 2026 spring-forward: 2026-03-08 07:00Z; fall-back: 2026-11-01 06:00Z.
        assert_eq!(offset_at(&zone, "2026-03-08T06:59:59Z"), -5 * 3600);
        assert_eq!(offset_at(&zone, "2026-03-08T07:00:00Z"), -4 * 3600);
        assert_eq!(offset_at(&zone, "2026-11-01T05:59:59Z"), -4 * 3600);
        assert_eq!(offset_at(&zone, "2026-11-01T06:00:00Z"), -5 * 3600);
    }

    #[test]
    fn local_gap_and_fold_are_reported_like_chrono() {
        let Some(zone) = montreal() else { return };
        let gap = NaiveDate::from_ymd_opt(2026, 3, 8)
            .unwrap()
            .and_hms_opt(2, 30, 0)
            .unwrap();
        assert_eq!(zone.offset_from_local_datetime(&gap), LocalResult::None);
        let fold = NaiveDate::from_ymd_opt(2026, 11, 1)
            .unwrap()
            .and_hms_opt(1, 30, 0)
            .unwrap();
        assert_eq!(
            zone.offset_from_local_datetime(&fold),
            LocalResult::Ambiguous(
                FixedOffset::west_opt(4 * 3600).unwrap(),
                FixedOffset::west_opt(5 * 3600).unwrap()
            )
        );
    }

    #[test]
    fn date_only_midnight_uses_the_offset_in_force_that_day() {
        let Some(zone) = montreal() else { return };
        let summer = crate::shared::utils::parse_date_in("2026-07-01", &zone).unwrap();
        assert_eq!(summer.to_rfc3339(), "2026-07-01T04:00:00+00:00");
        let winter = crate::shared::utils::parse_date_in("2026-01-01", &zone).unwrap();
        assert_eq!(winter.to_rfc3339(), "2026-01-01T05:00:00+00:00");
    }
}
