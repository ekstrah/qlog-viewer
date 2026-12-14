//! Shared QUIC helpers (spec §5.9): packet number spaces, RawInfo lengths and
//! ACK ranges.

use serde::Deserialize;

use crate::num::Uint64;

/// quic-events-14 §8.7, Figure 47. `$PacketNumberSpace` is a socket, so other
/// values may appear; they have no variant here and are never matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PacketNumberSpace {
    Initial,
    Handshake,
    ApplicationData,
}

impl PacketNumberSpace {
    /// The space named by a `packet_number_space` value (quic-events-14 §8.7).
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "initial" => Some(Self::Initial),
            "handshake" => Some(Self::Handshake),
            "application_data" => Some(Self::ApplicationData),
            _ => None,
        }
    }

    /// The space a packet type implies (quic-events-14 §5.5: "header.packet_type
    /// implies them for the packet types that have them"; §8.6). Other types,
    /// including unknown ones, have no packet number space.
    pub fn of_packet_type(packet_type: &str) -> Option<Self> {
        match packet_type {
            "initial" => Some(Self::Initial),
            "handshake" => Some(Self::Handshake),
            "0RTT" | "1RTT" => Some(Self::ApplicationData),
            _ => None,
        }
    }
}

/// For an optional field the view reads: `#[serde(default, deserialize_with =
/// "present")]` makes an absent key `None` and an explicit `null` an error,
/// since `? key: T` allows absence but never null (spec §9.2).
pub fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// RawInfo (main-schema-15 §10, Figure 41); only the fields the views read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct RawInfo {
    #[serde(default, deserialize_with = "present")]
    pub length: Option<Uint64>,
    #[serde(default, deserialize_with = "present")]
    pub payload_length: Option<Uint64>,
    #[serde(default, deserialize_with = "present")]
    pub data: Option<String>,
}

impl RawInfo {
    /// `length`, else derived from `data` (main-schema-15 §11.4).
    pub fn length(&self) -> Option<u64> {
        self.length
            .map(|n| n.0)
            .or_else(|| self.data.as_deref().and_then(hex_len))
    }
}

/// The byte count of a hexstring (main-schema-15 §1.2, Figure 1:
/// `([0-9a-f]{2})*`), or `None` if `hex` is not one.
pub fn hex_len(hex: &str) -> Option<u64> {
    let valid = hex.len().is_multiple_of(2)
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    valid.then_some(hex.len() as u64 / 2)
}

/// One AckRange (quic-events-14 §8.13.3, `AckRange = [1*2 uint64]`): `[n]` is
/// one packet, `[a, b]` the packets a to b inclusive. An inverted range
/// (`a > b`) parses; [`AckRange::is_inverted`] reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "Vec<Uint64>")]
pub struct AckRange {
    pub first: u64,
    pub last: u64,
}

impl TryFrom<Vec<Uint64>> for AckRange {
    type Error = String;

    fn try_from(v: Vec<Uint64>) -> Result<Self, String> {
        match v[..] {
            [n] => Ok(AckRange {
                first: n.0,
                last: n.0,
            }),
            [a, b] => Ok(AckRange {
                first: a.0,
                last: b.0,
            }),
            _ => Err(format!(
                "an AckRange has 1 or 2 numbers, not {} (quic-events-14 §8.13.3)",
                v.len()
            )),
        }
    }
}

impl AckRange {
    pub fn is_inverted(&self) -> bool {
        self.first > self.last
    }

    /// The positions in `sorted` (ascending packet numbers) that this range
    /// covers. Never enumerates the range, so `[0, 10^12]` costs a binary
    /// search (spec §5.9).
    pub fn positions(&self, sorted: &[u64]) -> std::ops::Range<usize> {
        if self.is_inverted() {
            return 0..0;
        }
        let start = sorted.partition_point(|&pn| pn < self.first);
        let end = sorted.partition_point(|&pn| pn <= self.last);
        start..end.max(start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranges(json: &str) -> Result<Vec<AckRange>, serde_json::Error> {
        serde_json::from_str(json)
    }

    #[test]
    fn packet_types_map_to_spaces() {
        use PacketNumberSpace::*;
        assert_eq!(PacketNumberSpace::of_packet_type("initial"), Some(Initial));
        assert_eq!(
            PacketNumberSpace::of_packet_type("handshake"),
            Some(Handshake)
        );
        assert_eq!(
            PacketNumberSpace::of_packet_type("0RTT"),
            Some(ApplicationData)
        );
        assert_eq!(
            PacketNumberSpace::of_packet_type("1RTT"),
            Some(ApplicationData)
        );
        for t in [
            "retry",
            "version_negotiation",
            "stateless_reset",
            "unknown",
            "1rtt",
        ] {
            assert_eq!(PacketNumberSpace::of_packet_type(t), None, "{t}");
        }
        assert_eq!(
            PacketNumberSpace::from_name("application_data"),
            Some(ApplicationData)
        );
        assert_eq!(PacketNumberSpace::from_name("1RTT"), None);
    }

    #[test]
    fn raw_length_prefers_length_then_hex_data() {
        let raw = |j: &str| serde_json::from_str::<RawInfo>(j).unwrap().length();
        assert_eq!(raw(r#"{"length": 1252, "data": "0514"}"#), Some(1252));
        assert_eq!(raw(r#"{"length": "1252"}"#), Some(1252));
        assert_eq!(raw(r#"{"data": "051428abff"}"#), Some(5));
        assert_eq!(raw(r#"{"data": "05AB"}"#), None);
        assert_eq!(raw(r#"{"data": "051"}"#), None);
        assert_eq!(raw(r#"{"payload_length": 9}"#), None);
        assert_eq!(raw("{}"), None);
    }

    #[test]
    fn ack_ranges_parse_both_forms_and_strings() {
        let r = ranges(r#"[[5], [7, 9], ["10", "10"], [20, "18"]]"#).unwrap();
        assert_eq!(
            r.iter().map(|r| (r.first, r.last)).collect::<Vec<_>>(),
            vec![(5, 5), (7, 9), (10, 10), (20, 18)]
        );
        assert!(r[3].is_inverted() && !r[2].is_inverted());
        assert!(ranges("[[]]").is_err());
        assert!(ranges("[[1, 2, 3]]").is_err());
        assert!(ranges(r#"[[-1]]"#).is_err());
    }

    #[test]
    fn ranges_intersect_sorted_packet_numbers_without_enumerating() {
        let sent = [0, 1, 2, 5, 8, 9, 100];
        let at = |first, last| AckRange { first, last }.positions(&sent);
        assert_eq!(at(1, 5), 1..4);
        assert_eq!(at(5, 5), 3..4);
        assert_eq!(at(3, 4), 3..3);
        assert_eq!(at(0, 1_000_000_000_000), 0..7);
        assert_eq!(at(101, u64::MAX), 7..7);
        assert_eq!(at(10, 5), 0..0);
        assert_eq!(AckRange { first: 0, last: 9 }.positions(&[]), 0..0);
    }
}
