//! Durations given by a mode, in milliseconds.
//!
//! Lua has one number type, and a mode computing a delay (`lerp(7000, 450, t)`, `base / speed`)
//! naturally ends up with a fraction. Every millisecond argument takes any finite, non-negative
//! number and rounds it, rather than rejecting `1234.5` as "out of range" for an integer.

use std::time::Duration;

use serde::{Deserialize, Deserializer, de::Error as _};

fn check(ms: f64) -> Result<u64, String> {
    if ms.is_finite() && ms >= 0.0 {
        Ok(ms.round() as u64)
    } else {
        Err(format!(
            "a duration must be a non-negative number of milliseconds, not {ms}"
        ))
    }
}

/// `ms` as a whole number of milliseconds, for an argument named `what` in the error.
pub fn whole(ms: f64, what: &str) -> mlua::Result<u64> {
    check(ms).map_err(|err| mlua::Error::runtime(format!("`{what}`: {err}")))
}

/// `ms` as a [`Duration`], for an argument named `what` in the error.
pub fn duration(ms: f64, what: &str) -> mlua::Result<Duration> {
    whole(ms, what).map(Duration::from_millis)
}

/// For a `duration` field of an options table: `#[serde(deserialize_with = ...)]`.
pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    check(f64::deserialize(deserializer)?).map_err(D::Error::custom)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractions_round_and_bad_values_are_refused() {
        assert_eq!(whole(0.0, "t").unwrap(), 0);
        assert_eq!(whole(1234.4, "t").unwrap(), 1234);
        assert_eq!(whole(1234.5, "t").unwrap(), 1235);
        assert!(whole(-1.0, "t").is_err());
        assert!(whole(f64::NAN, "t").is_err());
        assert!(whole(f64::INFINITY, "t").is_err());
    }
}
