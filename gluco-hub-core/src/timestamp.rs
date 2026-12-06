// SPDX-License-Identifier: AGPL-3.0-or-later

use std::cmp::Ordering;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

/// A UTC instant used by the glucose pipeline.
///
/// JSON uses RFC 3339 with `Z` and 0, 3, 6, or 9 fractional digits,
/// matching the persisted reading format.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Timestamp {
    instant: jiff::Timestamp,
    leap_second: bool,
}

impl Timestamp {
    pub fn now() -> Self {
        Self::from(jiff::Timestamp::now())
    }

    pub fn from_unix_seconds(seconds: i64) -> Option<Self> {
        jiff::Timestamp::from_second(seconds).ok().map(Self::from)
    }

    pub fn from_unix_millis(millis: i64) -> Option<Self> {
        jiff::Timestamp::from_millisecond(millis)
            .ok()
            .map(Self::from)
    }

    /// Interpret a fractional nanosecond count using the former Chrono
    /// convention: values from 1 to 2 billion denote a leap second.
    pub fn from_unix_parts(seconds: i64, nanoseconds: u32) -> Option<Self> {
        let leap_second = nanoseconds >= 1_000_000_000;
        if nanoseconds >= 2_000_000_000 || (leap_second && seconds.rem_euclid(60) != 59) {
            return None;
        }
        let instant = jiff::Timestamp::from_second(seconds)
            .ok()?
            .checked_add(std::time::Duration::from_nanos(u64::from(
                nanoseconds % 1_000_000_000,
            )))
            .ok()?;
        Some(Self {
            instant,
            leap_second,
        })
    }

    pub fn unix_seconds(self) -> i64 {
        self.instant.as_nanosecond().div_euclid(1_000_000_000) as i64
    }

    pub fn unix_millis(self) -> i64 {
        let millis = self.instant.as_nanosecond().div_euclid(1_000_000) as i64;
        millis + if self.leap_second { 1_000 } else { 0 }
    }

    /// Format with a numeric UTC offset, as used in the LLU diagnostic output.
    pub fn to_rfc3339(self) -> String {
        self.restore_leap_second(format!(
            "{:.*}",
            self.precision(),
            self.instant.display_with_offset(jiff::tz::Offset::UTC)
        ))
    }

    fn precision(self) -> usize {
        let fraction = self.instant.subsec_nanosecond();
        if fraction == 0 {
            0
        } else if fraction % 1_000_000 == 0 {
            3
        } else if fraction % 1_000 == 0 {
            6
        } else {
            9
        }
    }

    fn restore_leap_second(self, mut formatted: String) -> String {
        if self.leap_second {
            let seconds = formatted.find('T').expect("RFC 3339 has a time separator") + 7;
            formatted.replace_range(seconds..seconds + 2, "60");
        }
        formatted
    }
}

impl From<jiff::Timestamp> for Timestamp {
    fn from(timestamp: jiff::Timestamp) -> Self {
        Self {
            instant: timestamp,
            leap_second: false,
        }
    }
}

impl Ord for Timestamp {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.unix_seconds(), self.leap_second, self.instant).cmp(&(
            other.unix_seconds(),
            other.leap_second,
            other.instant,
        ))
    }
}

impl PartialOrd for Timestamp {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.leap_second {
            let formatted = format!("{:.*}", self.precision(), self.instant);
            return serializer.serialize_str(&self.restore_leap_second(formatted));
        }
        serializer.collect_str(&format_args!("{:.*}", self.precision(), self.instant))
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let instant = text.parse::<jiff::Timestamp>().map_err(D::Error::custom)?;
        // Jiff parses :60 as :59; retain the marker for legacy JSON and Unix milliseconds.
        let leap_second = text
            .find(['T', 't', ' '])
            .is_some_and(|separator| text.get(separator + 7..separator + 9) == Some("60"));
        Ok(Self {
            instant,
            leap_second,
        })
    }
}
