//! Unsigned integers that may arrive as JSON numbers or as base-10 JSON strings.
//!
//! main-schema-15 §11.3: I-JSON serializers MAY write uint64 values as JSON
//! strings, and parsers SHOULD accept both forms. Every unsigned-integer field
//! read by qlog-core goes through these newtypes.

use std::fmt;

use serde::de::{self, Deserialize, Deserializer, Unexpected, Visitor};

/// A `uint64` (main-schema-15 §11.3), from a JSON number or a base-10 string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Uint64(pub u64);

/// A `uint32`, from a JSON number or a base-10 string (same rule as [`Uint64`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Uint32(pub u32);

struct UintVisitor;

impl Visitor<'_> for UintVisitor {
    type Value = u64;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an unsigned integer as a JSON number or a base-10 JSON string")
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<u64, E> {
        Ok(v)
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<u64, E> {
        u64::try_from(v).map_err(|_| E::invalid_value(Unexpected::Signed(v), &self))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<u64, E> {
        // Plain base-10 digits only: no sign, no spaces, no exponent.
        if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
            return Err(E::invalid_value(Unexpected::Str(v), &self));
        }
        v.parse::<u64>()
            .map_err(|_| E::invalid_value(Unexpected::Str(v), &self))
    }
}

impl<'de> Deserialize<'de> for Uint64 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(UintVisitor).map(Uint64)
    }
}

impl<'de> Deserialize<'de> for Uint32 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = d.deserialize_any(UintVisitor)?;
        u32::try_from(v)
            .map(Uint32)
            .map_err(|_| de::Error::invalid_value(Unexpected::Unsigned(v), &"a uint32"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u64_of(json: &str) -> Option<u64> {
        serde_json::from_str::<Uint64>(json).ok().map(|v| v.0)
    }

    fn u32_of(json: &str) -> Option<u32> {
        serde_json::from_str::<Uint32>(json).ok().map(|v| v.0)
    }

    #[test]
    fn accepts_numbers_and_strings() {
        assert_eq!(u64_of("42"), Some(42));
        assert_eq!(u64_of("\"42\""), Some(42));
        assert_eq!(u64_of("\"18446744073709551615\""), Some(u64::MAX));
        assert_eq!(u64_of("18446744073709551615"), Some(u64::MAX));
        assert_eq!(u32_of("\"4294967295\""), Some(u32::MAX));
    }

    #[test]
    fn rejects_everything_else() {
        for bad in [
            "-1",
            "1.5",
            "1e3",
            "\"\"",
            "\"+5\"",
            "\"-5\"",
            "\" 5\"",
            "\"0x10\"",
            "\"18446744073709551616\"",
            "null",
            "true",
            "[]",
            "{}",
        ] {
            assert_eq!(u64_of(bad), None, "{bad}");
        }
        assert_eq!(u32_of("4294967296"), None);
        assert_eq!(u32_of("\"4294967296\""), None);
    }
}
