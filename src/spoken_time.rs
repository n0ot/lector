use jiff::{Timestamp, Zoned, fmt::strtime, tz::TimeZone};
use std::str::FromStr;

pub(crate) const DEFAULT_FORMAT: &str = "%-I:%M %p";

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("time format must not be empty")]
    Empty,
    #[error("invalid Jiff strftime format: {0}")]
    Invalid(#[source] jiff::Error),
    #[error("time format must not produce control characters")]
    ControlCharacters,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Format(String);

impl Format {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for Format {
    fn default() -> Self {
        Self::from_str(DEFAULT_FORMAT).expect("the built-in spoken time format is valid")
    }
}

impl FromStr for Format {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.is_empty() {
            return Err(Error::Empty);
        }
        // Validate against a complete zoned value. This catches malformed and
        // unsupported directives at assignment time, before the say-time
        // command can observe the format.
        let sample = Zoned::new(Timestamp::UNIX_EPOCH, TimeZone::UTC);
        format_zoned(&sample, value)?;
        Ok(Self(value.to_owned()))
    }
}

pub(crate) fn format(
    timestamp: Timestamp,
    time_zone: TimeZone,
    format: &Format,
) -> Result<String, Error> {
    let zoned = timestamp.to_zoned(time_zone);
    format_zoned(&zoned, format.as_str())
}

fn format_zoned(zoned: &Zoned, format: &str) -> Result<String, Error> {
    let rendered = strtime::format(format, zoned).map_err(Error::Invalid)?;
    if rendered.chars().any(char::is_control) {
        return Err(Error::ControlCharacters);
    }
    Ok(rendered)
}

#[cfg(test)]
mod tests {
    use super::{Format, format};
    use jiff::{civil::date, tz::TimeZone};
    use std::str::FromStr;

    fn at(hour: i8, minute: i8) -> jiff::Timestamp {
        date(2026, 7, 8)
            .at(hour, minute, 0, 0)
            .to_zoned(TimeZone::UTC)
            .unwrap()
            .timestamp()
    }

    #[test]
    fn default_format_covers_clock_boundaries_without_a_leading_hour_zero() {
        let format = Format::default();
        for (hour, minute, expected) in [
            (0, 0, "12:00 AM"),
            (9, 5, "9:05 AM"),
            (12, 0, "12:00 PM"),
            (13, 7, "1:07 PM"),
        ] {
            assert_eq!(
                super::format(at(hour, minute), TimeZone::UTC, &format).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn valid_override_formats_the_injected_instant_and_zone() {
        let configured_format = Format::from_str("%H:%M").unwrap();
        assert_eq!(
            format(at(21, 5), TimeZone::UTC, &configured_format).unwrap(),
            "21:05"
        );
    }

    #[test]
    fn rejects_empty_invalid_and_control_character_output() {
        assert!(
            Format::from_str("")
                .unwrap_err()
                .to_string()
                .contains("empty")
        );
        assert!(
            Format::from_str("%")
                .unwrap_err()
                .to_string()
                .contains("invalid Jiff strftime")
        );
        assert!(
            Format::from_str("%H%n%M")
                .unwrap_err()
                .to_string()
                .contains("control characters")
        );
    }
}
