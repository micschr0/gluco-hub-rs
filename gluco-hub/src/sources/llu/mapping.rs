// SPDX-License-Identifier: AGPL-3.0-or-later

//! Pure conversions between LLU wire-format and core domain types.
//!
//! Trend integer mapping: 1=SingleDown, 2=FortyFiveDown, 3=Flat,
//! 4=FortyFiveUp, 5=SingleUp; everything else → `NotComputable`.
//!
//! Timestamp handling — LLU `Timestamp` is **local wall-clock time**
//! of the patient's phone, NOT UTC. Empirical observation against
//! `api-de.libreview.io` for a CEST patient: timestamps come back as
//! `5/9/2026 2:43:50 AM` while wall-clock UTC was `00:43:50Z` — a clean
//! +2h offset matching CEST. The earlier assumption (and the JSON
//! comment claiming UTC) was wrong; LLU clearly returns the value the
//! phone displays.
//!
//! To convert correctly we need the patient's IANA timezone, which the
//! API itself does NOT include. The bridge therefore takes it from
//! configuration (`[source.llu] timezone = "Europe/Berlin"`); default
//! `UTC` preserves prior behaviour for deployments that already lived
//! with the offset or run in a UTC patient.
//!
//! `FactoryTimestamp` (sensor RTC) is also local and would need the same
//! treatment; staying with `Timestamp` keeps the wire surface minimal.

use gluco_hub_core::Timestamp;
use gluco_hub_core::{GlucoseMgDl, PatientId, Reading, SourceId, Trend};
use jiff::{
    civil::DateTime,
    tz::{AmbiguousOffset, TimeZone},
};

use super::error::LluError;
use super::wire::GlucoseMeasurement;
use tracing::warn;

/// LLU `Timestamp` field format: month/day/year with a 12-hour AM/PM clock
/// in the patient's local wall-clock. Accepts both single- and
/// zero-padded month/day/hour.
const LLU_TIMESTAMP_FORMAT: &str = "%m/%d/%Y %I:%M:%S %p";

/// Map an LLU `TrendArrow` integer to the bridge's `Trend` enum. Unknown
/// values fall back to `Trend::NotComputable` to mirror the reference
/// port's behaviour — LLU silently introduces values from time to time.
pub fn trend_from_llu(value: Option<u8>) -> Trend {
    match value {
        Some(1) => Trend::SingleDown,
        Some(2) => Trend::FortyFiveDown,
        Some(3) => Trend::Flat,
        Some(4) => Trend::FortyFiveUp,
        Some(5) => Trend::SingleUp,
        _ => Trend::NotComputable,
    }
}

/// Parse an LLU timestamp string into a UTC instant. `source_tz` is
/// the patient's local IANA timezone (e.g. `Europe/Berlin`); the parsed
/// naive value is interpreted as wall-clock-in-`source_tz` and converted
/// to UTC. Ambiguous local times during a DST fall-back are resolved to
/// the earlier instant; non-existent local times (DST spring-forward gap)
/// are rejected as `BadTimestamp` — both cases are degenerate for a
/// glucose stream and an explicit error is better than silent coercion.
pub fn parse_llu_timestamp(raw: &str, source_tz: &TimeZone) -> Result<Timestamp, LluError> {
    let bad_timestamp = || LluError::BadTimestamp {
        raw: raw.to_owned(),
    };
    let wall_time = DateTime::strptime(LLU_TIMESTAMP_FORMAT, raw).map_err(|_| bad_timestamp())?;
    let resolved = source_tz.to_ambiguous_timestamp(wall_time);
    if matches!(resolved.offset(), AmbiguousOffset::Gap { .. }) {
        return Err(bad_timestamp());
    }
    let instant = resolved.earlier().map_err(|_| bad_timestamp())?;
    if raw
        .split_ascii_whitespace()
        .nth(1)
        .is_some_and(|time| time.ends_with(":60"))
    {
        return Timestamp::from_unix_parts(instant.as_second(), 1_000_000_000)
            .ok_or_else(bad_timestamp);
    }
    Ok(Timestamp::from(instant))
}

/// Pick the measurement with the newest parseable timestamp from a
/// graph-data slice. Returns `None` when the slice is empty or every
/// timestamp fails to parse. Centralised here so callers (the dryrun
/// probe, future TUI views) don't reach into [`parse_llu_timestamp`]
/// directly.
pub fn newest_measurement<'a>(
    graph_data: &'a [GlucoseMeasurement],
    source_tz: &TimeZone,
) -> Option<(Timestamp, &'a GlucoseMeasurement)> {
    graph_data
        .iter()
        .filter_map(|m| {
            let ts = m.timestamp.as_deref()?;
            parse_llu_timestamp(ts, source_tz).ok().map(|t| (t, m))
        })
        .max_by_key(|(t, _)| *t)
}

/// Build a normalised `Reading` from an LLU `GlucoseMeasurement` and the
/// owning patient/source identifiers.
///
/// Malformed input (missing `Timestamp`/`ValueInMgPerDl`, an unparseable
/// timestamp, or an out-of-range glucose value) is logged at `warn` and
/// skipped — the function returns `None` rather than an error, so one bad
/// measurement in a `graphData` batch never aborts the rest of the poll.
pub fn reading_from_measurement(
    m: &GlucoseMeasurement,
    patient_id: &PatientId,
    source_id: &SourceId,
    source_tz: &TimeZone,
) -> Option<Reading> {
    let raw_ts = match &m.timestamp {
        Some(ts) => ts.as_str(),
        None => {
            warn!("LLU glucose measurement missing Timestamp, skipping");
            return None;
        }
    };
    let timestamp = match parse_llu_timestamp(raw_ts, source_tz) {
        Ok(t) => t,
        Err(e) => {
            warn!(
                error_code = e.error_code(),
                "LLU glucose measurement bad timestamp, skipping"
            );
            return None;
        }
    };
    let mgdl = match m.value_in_mg_per_dl {
        Some(v) => v,
        None => {
            warn!("LLU glucose measurement missing ValueInMgPerDl, skipping");
            return None;
        }
    };
    let glucose = match GlucoseMgDl::new(mgdl) {
        Ok(g) => g,
        Err(_) => {
            warn!("LLU glucose value out of range, skipping");
            return None;
        }
    };
    let trend = trend_from_llu(m.trend_arrow);
    Some(Reading {
        patient_id: patient_id.clone(),
        source_id: source_id.clone(),
        timestamp,
        glucose,
        trend,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measurement(timestamp: &str, value: f64, trend: Option<u8>) -> GlucoseMeasurement {
        GlucoseMeasurement {
            timestamp: Some(timestamp.to_string()),
            value_in_mg_per_dl: Some(value),
            trend_arrow: trend,
        }
    }

    #[test]
    fn trend_known_values() {
        assert_eq!(trend_from_llu(Some(1)), Trend::SingleDown);
        assert_eq!(trend_from_llu(Some(2)), Trend::FortyFiveDown);
        assert_eq!(trend_from_llu(Some(3)), Trend::Flat);
        assert_eq!(trend_from_llu(Some(4)), Trend::FortyFiveUp);
        assert_eq!(trend_from_llu(Some(5)), Trend::SingleUp);
    }

    #[test]
    fn trend_unknown_falls_back() {
        assert_eq!(trend_from_llu(None), Trend::NotComputable);
        assert_eq!(trend_from_llu(Some(0)), Trend::NotComputable);
        assert_eq!(trend_from_llu(Some(7)), Trend::NotComputable);
        assert_eq!(trend_from_llu(Some(99)), Trend::NotComputable);
    }

    #[test]
    fn timestamp_parses_padded_and_unpadded_in_utc() {
        let parsed = parse_llu_timestamp("03/26/2024 04:38:38 PM", &TimeZone::UTC).unwrap();
        assert_eq!(parsed.to_rfc3339(), "2024-03-26T16:38:38+00:00");
        let parsed = parse_llu_timestamp("3/26/2024 4:38:38 PM", &TimeZone::UTC).unwrap();
        assert_eq!(parsed.to_rfc3339(), "2024-03-26T16:38:38+00:00");
    }

    #[test]
    fn timestamp_converts_berlin_local_to_utc_during_cet() {
        let berlin = TimeZone::get("Europe/Berlin").unwrap();
        let parsed = parse_llu_timestamp("3/26/2024 4:38:38 PM", &berlin).unwrap();
        assert_eq!(parsed.to_rfc3339(), "2024-03-26T15:38:38+00:00");
    }

    #[test]
    fn timestamp_converts_berlin_local_to_utc_during_cest() {
        // 2024-04-01 is past the spring-forward; Berlin is CEST = +02:00.
        let berlin = TimeZone::get("Europe/Berlin").unwrap();
        let parsed = parse_llu_timestamp("4/1/2024 4:38:38 PM", &berlin).unwrap();
        assert_eq!(parsed.to_rfc3339(), "2024-04-01T14:38:38+00:00");
    }

    #[test]
    fn bundled_berlin_rules_reject_gap_and_choose_earlier_fold() {
        let berlin = TimeZone::get("Europe/Berlin").unwrap();
        let gap = parse_llu_timestamp("3/31/2024 2:30:00 AM", &berlin).unwrap_err();
        assert_eq!(gap.error_code(), "LLU007");
        let fold = parse_llu_timestamp("10/27/2024 2:30:00 AM", &berlin).unwrap();
        assert_eq!(fold.to_rfc3339(), "2024-10-27T00:30:00+00:00");
    }

    #[test]
    fn timestamp_preserves_legacy_leap_second() {
        let leap = parse_llu_timestamp("12/31/2016 11:59:60 PM", &TimeZone::UTC).unwrap();
        assert_eq!(leap.to_rfc3339(), "2016-12-31T23:59:60+00:00");
        assert_eq!(leap.unix_millis(), 1_483_228_800_000);
    }

    #[test]
    fn timestamp_rejects_malformed() {
        let err = parse_llu_timestamp("yesterday", &TimeZone::UTC).unwrap_err();
        assert!(matches!(err, LluError::BadTimestamp { ref raw } if raw == "yesterday"));
        assert_eq!(err.error_code(), "LLU007");
    }

    #[test]
    fn reading_from_measurement_happy_path() {
        let p = PatientId::new("p1").unwrap();
        let s = SourceId::new("llu").unwrap();
        let m = measurement("3/26/2024 4:38:38 PM", 142.0, Some(3));
        let r =
            reading_from_measurement(&m, &p, &s, &TimeZone::UTC).expect("should produce reading");
        assert_eq!(r.glucose.get(), 142.0);
        assert_eq!(r.trend, Trend::Flat);
        assert_eq!(r.patient_id.as_str(), "p1");
        assert_eq!(r.source_id.as_str(), "llu");
        assert_eq!(r.timestamp.to_rfc3339(), "2024-03-26T16:38:38+00:00");
    }

    #[test]
    fn reading_from_measurement_rejects_out_of_range_glucose() {
        let p = PatientId::new("p1").unwrap();
        let s = SourceId::new("llu").unwrap();
        let m = measurement("3/26/2024 4:38:38 PM", 9000.0, Some(3));
        let r = reading_from_measurement(&m, &p, &s, &TimeZone::UTC);
        assert!(r.is_none(), "out-of-range glucose should yield None");
    }

    #[test]
    fn reading_from_measurement_skips_bad_timestamp() {
        let p = PatientId::new("p1").unwrap();
        let s = SourceId::new("llu").unwrap();
        let m = measurement("nope", 142.0, Some(3));
        let r = reading_from_measurement(&m, &p, &s, &TimeZone::UTC);
        assert!(r.is_none(), "bad timestamp should yield None");
    }

    #[test]
    fn reading_handles_missing_trend_arrow() {
        let p = PatientId::new("p1").unwrap();
        let s = SourceId::new("llu").unwrap();
        let m = measurement("3/26/2024 4:38:38 PM", 142.0, None);
        let r =
            reading_from_measurement(&m, &p, &s, &TimeZone::UTC).expect("should produce reading");
        assert_eq!(r.trend, Trend::NotComputable);
    }
}
