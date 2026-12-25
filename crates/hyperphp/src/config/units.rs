//! Durations and sizes, as the options and the configuration file write them: `30s`, `250ms`,
//! `2m`, `1M`, `512K`.

use std::{borrow::Cow, fmt, str::FromStr, time::Duration};

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, de};

pub fn parse_duration(value: &str) -> Result<Duration, String> {
    let (number, unit) = value
        .find(|c: char| !c.is_ascii_digit())
        .map_or((value, "s"), |at| value.split_at(at));
    let number: u64 = number.parse().map_err(|_| format!("invalid duration `{value}`"))?;

    match unit {
        "ms" => Ok(Duration::from_millis(number)),
        "s" => Ok(Duration::from_secs(number)),
        "m" => Ok(Duration::from_secs(number * 60)),
        "h" => Ok(Duration::from_secs(number * 3600)),
        _ => Err(format!("invalid duration unit in `{value}`, use ms, s, m or h")),
    }
}

/// A number of bytes: `1048576`, `1024K`, `1M`, `1G` (powers of 1024, as in php.ini).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSize(pub u64);

impl FromStr for ByteSize {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        let trimmed = value.trim();
        let (number, unit) = trimmed
            .find(|c: char| !c.is_ascii_digit())
            .map_or((trimmed, ""), |at| trimmed.split_at(at));
        let number: u64 = number.parse().map_err(|_| format!("invalid size `{value}`"))?;
        let factor = match unit.trim().trim_end_matches(['b', 'B']).to_ascii_uppercase().as_str() {
            "" => 1,
            "K" | "KI" => 1 << 10,
            "M" | "MI" => 1 << 20,
            "G" | "GI" => 1 << 30,
            _ => return Err(format!("invalid size unit in `{value}`, use K, M or G")),
        };
        number
            .checked_mul(factor)
            .map(Self)
            .ok_or_else(|| format!("size `{value}` too large"))
    }
}

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A number of PHP workers, or a range they scale in: `16`, `4..32`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerCount {
    Fixed(usize),
    Range(usize, usize),
}

impl FromStr for WorkerCount {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        let number = |n: &str| {
            n.trim()
                .parse::<usize>()
                .ok()
                .filter(|&n| n > 0)
                .ok_or_else(|| format!("invalid number of workers `{value}`: a number above 0, or MIN..MAX"))
        };
        match value.split_once("..") {
            Some((min, max)) => {
                let (min, max) = (number(min)?, number(max)?);
                if min > max {
                    return Err(format!("invalid number of workers `{value}`: MIN is above MAX"));
                }
                Ok(Self::Range(min, max))
            }
            None => number(value).map(Self::Fixed),
        }
    }
}

impl<'de> Deserialize<'de> for WorkerCount {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Count {
            Number(usize),
            String(String),
            Range { min: usize, max: usize },
        }
        match Count::deserialize(deserializer)? {
            Count::Number(n) => format!("{n}").parse(),
            Count::String(value) => value.parse(),
            Count::Range { min, max } => format!("{min}..{max}").parse(),
        }
        .map_err(de::Error::custom)
    }
}

/// A string or a number in the configuration file: `30s` or `30`.
#[derive(Deserialize)]
#[serde(untagged)]
enum StringOrNumber {
    String(String),
    Number(u64),
}

/// A duration: `30s`, `250ms`, or a number of seconds.
pub fn duration<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Duration>, D::Error> {
    match StringOrNumber::deserialize(deserializer)? {
        StringOrNumber::String(value) => parse_duration(&value).map(Some).map_err(de::Error::custom),
        StringOrNumber::Number(seconds) => Ok(Some(Duration::from_secs(seconds))),
    }
}

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match StringOrNumber::deserialize(deserializer)? {
            StringOrNumber::String(value) => value.parse().map_err(de::Error::custom),
            StringOrNumber::Number(bytes) => Ok(Self(bytes)),
        }
    }
}

/// A value read with its `FromStr`, as the options read it.
pub fn from_str<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: FromStr,
    T::Err: fmt::Display,
{
    String::deserialize(deserializer)?.parse().map_err(de::Error::custom)
}

/// The schema of a type read from a string or a number.
macro_rules! text_schema {
    ($type:ident, $name:literal, $schema:tt) => {
        impl JsonSchema for $type {
            fn schema_name() -> Cow<'static, str> {
                $name.into()
            }

            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                json_schema!($schema)
            }
        }
    };
}

/// The schema of the fields read with [`duration`].
pub struct DurationSchema;

text_schema!(DurationSchema, "Duration", {
    "description": "A duration: `30s`, `250ms`, `2m`, `1h`, or a number of seconds.",
    "type": ["string", "integer"],
    "minimum": 0,
    "pattern": r"^\d+(ms|s|m|h)?$|\$\{",
});

text_schema!(ByteSize, "ByteSize", {
    "description": "A size: `512K`, `1M`, `1G`, or a number of bytes.",
    "type": ["string", "integer"],
    "minimum": 0,
    "pattern": r"^\d+ *([KMGkmg][iI]?)?[bB]?$|\$\{",
});

text_schema!(WorkerCount, "WorkerCount", {
    "description": "A number of workers, or a range they scale in: `16`, `4..32`.",
    "anyOf": [
        { "type": ["string", "integer"], "minimum": 1, "pattern": r"^\d+( *\.\. *\d+)?$|\$\{" },
        {
            "type": "object",
            "properties": {
                "min": { "type": "integer", "minimum": 1 },
                "max": { "type": "integer", "minimum": 1 },
            },
            "required": ["min", "max"],
            "additionalProperties": false,
        },
    ],
});

/// One value or a list of them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[schemars(inline)]
#[serde(untagged)]
pub enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

impl<T> OneOrMany<T> {
    pub fn into_vec(self) -> Vec<T> {
        match self {
            Self::One(one) => vec![one],
            Self::Many(many) => many,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("30"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_duration("250ms"), Ok(Duration::from_millis(250)));
        assert_eq!(parse_duration("2m"), Ok(Duration::from_secs(120)));
        assert_eq!(parse_duration("1h"), Ok(Duration::from_secs(3600)));
        assert!(parse_duration("2d").is_err());
        assert!(parse_duration("s").is_err());
    }

    #[test]
    fn worker_counts() {
        assert_eq!("16".parse(), Ok(WorkerCount::Fixed(16)));
        assert_eq!("4..32".parse(), Ok(WorkerCount::Range(4, 32)));
        assert!("0".parse::<WorkerCount>().is_err());
        assert!("8..4".parse::<WorkerCount>().is_err());
        assert!("a..4".parse::<WorkerCount>().is_err());
    }

    #[test]
    fn sizes() {
        assert_eq!("1048576".parse(), Ok(ByteSize(1 << 20)));
        assert_eq!("512K".parse(), Ok(ByteSize(512 << 10)));
        assert_eq!("1M".parse(), Ok(ByteSize(1 << 20)));
        assert_eq!("2MiB".parse(), Ok(ByteSize(2 << 20)));
        assert_eq!("1g".parse(), Ok(ByteSize(1 << 30)));
        assert!("1T".parse::<ByteSize>().is_err());
        assert!("M".parse::<ByteSize>().is_err());
    }
}
