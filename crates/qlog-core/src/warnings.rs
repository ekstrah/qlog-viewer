//! Conformance warnings (spec §9.2): grouped by kind, each with a count and the
//! first few byte offsets, never one entry per event.

use std::collections::BTreeMap;

/// How many byte offsets are kept per warning kind.
pub const MAX_OFFSETS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WarningKind {
    /// `serialization_format` missing or not matching the detected format.
    SerializationFormat,
    /// `traces` is not an array, or one of its entries is not an object; skipped.
    MalformedTraces,
    /// A trace field (`title`, `description`, `vantage_point`, `common_fields`,
    /// `event_schemas`, `events`) has the wrong type; it was treated as absent.
    MalformedTraceField,
    /// The root `title` or `description` has the wrong type; treated as absent.
    MalformedRootField,
    /// A `common_fields` entry read by the viewer has the wrong type; ignored.
    MalformedCommonField,
    /// Trace `event_schemas` missing or `[]`.
    EventSchemasMissing,
    /// A trace without `events` that is not a `TraceError`.
    EventsMissing,
    /// An event that is not an object, or whose head fields have the wrong
    /// type; it was skipped.
    MalformedEvent,
    /// An event without a numeric `time`; it was skipped.
    EventMissingTime,
    /// An event without `name`; it was skipped.
    EventMissingName,
    /// An event without `data`; it was kept.
    EventMissingData,
    /// `clock_type` `"monotonic"` with an epoch other than `"unknown"`.
    MonotonicEpoch,
    /// An unknown `time_format` value; treated as `relative_to_epoch`.
    UnknownTimeFormat,
    /// A per-event `reference_time` that could not be reconciled with the trace's.
    ReferenceTimeMismatch,
    /// Events not in time order, including negative deltas.
    NotTimeOrdered,
    /// More than 65,535 distinct event names in one trace.
    TooManyNames,
    /// An event has its own value for a field that common_fields also sets, and the two differ; the event's value is used.
    CommonFieldOverride,
    /// `traces` is present but `[]`.
    TracesEmpty,
    /// Something other than whitespace follows the root object; ignored.
    TrailingData,
    /// The JSON is invalid where reading stopped; the rest of the file is not read.
    InvalidJson,
    /// A `packet_sent` or `packet_received` without its required `header`.
    PacketHeaderMissing,
    /// An event's `data` does not match the draft's definition; a view skipped it.
    MalformedEventData,
    /// An AckRange whose first number is above its second; ignored.
    InvertedAckRange,
    /// A `packet_lost` trigger that the draft does not define.
    LossTrigger,
    /// A `packet_sent` without a RawInfo length; the data plot counts packets.
    NoRawLength,
    /// An event whose resolved time is not a finite number.
    TimeNotFinite,
    /// An event whose time relative to the group's first event overflows.
    RelativeTimeOverflow,
    /// No packets matched across the two traces of a merged sequence
    /// diagram, so θ is not checked against them.
    ClockNoMatches,
    /// The matched packets allow no θ (θ_min > θ_max): the clocks drift.
    ClockDrift,
    /// A matched packet's send and receive times are too far apart to
    /// subtract; it is not used for the clock alignment.
    ClockPairOverflow,
    /// A `packet_dropped` trigger that the draft does not define.
    DropTrigger,
    /// A `packet_buffered` trigger that the draft does not define.
    BufferTrigger,
    /// A packet without a RawInfo length; left out of the Packets view.
    PacketNoLength,
    /// A long-header packet whose `raw.length − raw.payload_length − 16`
    /// is not a packet number size; its segments are not shown.
    PacketNumberSize,
    /// A packet sized from raw.data, or a 1-RTT packet, whose header size is
    /// impossible for its type; its segments are not shown.
    HeaderSize,
    /// A protected packet with `raw.length < raw.payload_length + 16`; its
    /// segments are not shown.
    PacketLengths,
    /// A CRYPTO frame without `raw.length`; it is not drawn.
    CryptoNoLength,
    /// A `frames_created` or `frames_parsed` whose `packet_numbers` and
    /// `frames` differ in length; its frames are attached to no packet.
    FramesPacketNumbers,
    /// A frame whose packet number matches no packet event without
    /// `frames`; it is attached to no packet.
    FramesUnattached,
    /// An HTTP/3 frame without a length; the rest of its stream is not
    /// mapped onto STREAM bytes.
    H3NoLength,
    /// A STREAM frame without `raw.length`; the Streams view's x axis is
    /// frame index.
    StreamNoLength,
    /// A packet whose frames' logged sizes add up to more than its payload;
    /// the frames past the end are cut.
    FramesOverflow,
}

impl WarningKind {
    /// One-line description shown in the warnings panel.
    pub fn message(self) -> &'static str {
        match self {
            Self::SerializationFormat => {
                "serialization_format is missing or does not match the file format"
            }
            Self::MalformedTraces => {
                "traces is not an array, or an entry of it is not an object; skipped"
            }
            Self::MalformedTraceField => "a trace field has the wrong type; treated as absent",
            Self::MalformedRootField => {
                "the file's title or description has the wrong type; treated as absent"
            }
            Self::MalformedCommonField => "a common_fields entry has the wrong type; ignored",
            Self::EventSchemasMissing => "event_schemas is missing or empty",
            Self::EventsMissing => "trace has no events field",
            Self::MalformedEvent => {
                "event is not an object or has a head field of the wrong type; skipped"
            }
            Self::EventMissingTime => "event has no numeric time; skipped",
            Self::EventMissingName => "event has no name; skipped",
            Self::EventMissingData => "event has no data",
            Self::MonotonicEpoch => "monotonic clock_type with an epoch other than \"unknown\"",
            Self::UnknownTimeFormat => "unknown time_format; treated as relative_to_epoch",
            Self::ReferenceTimeMismatch => {
                "per-event reference_time differs from the trace's and cannot be converted"
            }
            Self::NotTimeOrdered => "events are not in time order; sorted (stable)",
            Self::TooManyNames => "more than 65,535 distinct event names; the rest share one entry",
            Self::CommonFieldOverride => {
                "an event's value differs from common_fields; the event's value is used"
            }
            Self::TracesEmpty => "traces is an empty array",
            Self::TrailingData => "bytes follow the root object; ignored",
            Self::InvalidJson => {
                "invalid JSON here; reading stopped, the rest of the file is not read"
            }
            Self::PacketHeaderMissing => {
                "packet_sent or packet_received has no header; skipped by the view"
            }
            Self::MalformedEventData => {
                "event data does not match the draft's definition; skipped by the view"
            }
            Self::InvertedAckRange => "an ACK range is inverted (first > last); ignored",
            Self::LossTrigger => "packet_lost trigger is not a draft value",
            Self::NoRawLength => {
                "packet_sent has no raw length; the data plot counts packets, not bytes"
            }
            Self::TimeNotFinite => "the event's resolved time is not a finite number; skipped",
            Self::RelativeTimeOverflow => {
                "the time relative to the group's first event overflows; skipped"
            }
            Self::ClockNoMatches => {
                "no packets match between the two traces; the clock offset is not checked"
            }
            Self::ClockDrift => {
                "no clock offset fits every matched packet (clock drift); the midpoint is used"
            }
            Self::ClockPairOverflow => {
                "a matched packet's send and receive times overflow when subtracted; not used for the clock offset"
            }
            Self::DropTrigger => "packet_dropped trigger is not a draft value",
            Self::BufferTrigger => "packet_buffered trigger is not a draft value",
            Self::PacketNoLength => "packet has no raw length; left out of the Packets view",
            Self::PacketNumberSize => {
                "long-header raw.length minus payload_length and the 16-byte tag is not 1 to 4 packet number bytes; no segments shown"
            }
            Self::HeaderSize => {
                "the header size raw.length minus payload_length and the 16-byte tag leaves is impossible for its packet type; no segments shown"
            }
            Self::PacketLengths => {
                "raw.length is less than raw.payload_length plus the 16-byte tag; no segments shown"
            }
            Self::CryptoNoLength => "CRYPTO frame has no raw.length; not drawn",
            Self::FramesPacketNumbers => {
                "frames and packet_numbers differ in length; the frames are not attached to packets"
            }
            Self::FramesUnattached => {
                "a frame's packet number matches no packet event without frames (on its path, when the frames event has a path_id); not attached"
            }
            Self::H3NoLength => {
                "an HTTP/3 frame has no raw length; the rest of its stream is not mapped"
            }
            Self::StreamNoLength => {
                "STREAM frame has no raw.length; the Streams view's x axis is frame index"
            }
            Self::FramesOverflow => {
                "the packet's frame sizes add up to more than its payload (its whole length when it has no segments); the frames past the end are cut"
            }
        }
    }

    /// The draft rule (or spec limit) the warning relies on.
    pub fn rule(self) -> &'static str {
        match self {
            Self::SerializationFormat => "main-schema-15 §3",
            Self::MalformedTraces => "main-schema-15 §4",
            Self::MalformedTraceField => "main-schema-15 §4.2, §4.3, §5.1",
            Self::MalformedRootField => "main-schema-15 §3, Figure 2",
            Self::MalformedCommonField => "main-schema-15 §7.5",
            Self::EventSchemasMissing => "main-schema-15 §4.2, §5.1",
            Self::EventsMissing => "main-schema-15 §4.2",
            Self::MalformedEvent
            | Self::EventMissingTime
            | Self::EventMissingName
            | Self::EventMissingData => "main-schema-15 §7",
            Self::MonotonicEpoch
            | Self::UnknownTimeFormat
            | Self::ReferenceTimeMismatch
            | Self::NotTimeOrdered => "main-schema-15 §7.1",
            Self::TooManyNames => "viewer limit (u16 name ids)",
            Self::CommonFieldOverride => "main-schema-15 §7.5; multipath-00 §6",
            Self::TracesEmpty => "main-schema-15 §4, Figure 3",
            Self::TrailingData | Self::InvalidJson => "RFC 8259 §2; main-schema-15 §11.1",
            Self::PacketHeaderMissing => "quic-events-14 §5.5, §5.6",
            Self::MalformedEventData => {
                "spec §5.8; the event's definition in quic-events-14, h3-events-14 or multipath-00"
            }
            Self::InvertedAckRange => "quic-events-14 §8.13.3",
            Self::LossTrigger => "quic-events-14 §7.4",
            Self::NoRawLength => "spec §6.3; main-schema-15 §10",
            Self::TimeNotFinite => "main-schema-15 §7.1",
            Self::RelativeTimeOverflow => "spec §5.6",
            Self::ClockNoMatches | Self::ClockDrift | Self::ClockPairOverflow => {
                "spec §6.4 (clock alignment is viewer behavior; the drafts define none)"
            }
            Self::DropTrigger => "quic-events-14 §5.7",
            Self::BufferTrigger => "quic-events-14 §5.8",
            Self::PacketNoLength => "spec §6.6; main-schema-15 §10",
            Self::PacketNumberSize => "quic-events-14 §8.8; RFC 9000 §17.1",
            Self::HeaderSize => "RFC 9000 §17.2, §17.3.1; quic-events-14 §1.2",
            Self::PacketLengths => "quic-events-14 §1.2",
            Self::CryptoNoLength => "quic-events-14 §8.13.7",
            Self::FramesPacketNumbers => "quic-events-14 §5.14",
            Self::FramesUnattached => {
                "spec §5.8 (attachment is viewer behavior; quic-events-14 §5.14 defines only the index mapping)"
            }
            Self::H3NoLength => "spec §6.6; main-schema-15 §10",
            Self::StreamNoLength => "spec §6.5; quic-events-14 §8.13.9",
            Self::FramesOverflow => "main-schema-15 §10; quic-events-14 §1.2",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WarningEntry {
    pub count: u64,
    /// Byte offsets in the file of the first [`MAX_OFFSETS`] occurrences.
    pub offsets: Vec<u64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Warnings {
    map: BTreeMap<WarningKind, WarningEntry>,
}

impl Warnings {
    pub fn add(&mut self, kind: WarningKind, offset: Option<u64>) {
        let entry = self.map.entry(kind).or_default();
        entry.count += 1;
        if let Some(off) = offset
            && entry.offsets.len() < MAX_OFFSETS
        {
            entry.offsets.push(off);
        }
    }

    pub fn count(&self, kind: WarningKind) -> u64 {
        self.map.get(&kind).map_or(0, |e| e.count)
    }

    /// Total number of occurrences over all kinds.
    pub fn total(&self) -> u64 {
        self.map.values().map(|e| e.count).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (WarningKind, &WarningEntry)> {
        self.map.iter().map(|(k, e)| (*k, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_keeps_first_offsets() {
        let mut w = Warnings::default();
        for i in 0..20 {
            w.add(WarningKind::EventMissingData, Some(i * 10));
        }
        w.add(WarningKind::SerializationFormat, None);
        assert_eq!(w.count(WarningKind::EventMissingData), 20);
        assert_eq!(w.count(WarningKind::NotTimeOrdered), 0);
        assert_eq!(w.total(), 21);
        let (_, e) = w
            .iter()
            .find(|(k, _)| *k == WarningKind::EventMissingData)
            .unwrap();
        assert_eq!(e.offsets, vec![0, 10, 20, 30, 40, 50, 60, 70]);
    }

    #[test]
    fn every_kind_cites_a_rule() {
        use WarningKind::*;
        for k in [
            SerializationFormat,
            MalformedTraces,
            MalformedTraceField,
            MalformedRootField,
            MalformedCommonField,
            EventSchemasMissing,
            EventsMissing,
            MalformedEvent,
            EventMissingTime,
            EventMissingName,
            EventMissingData,
            MonotonicEpoch,
            UnknownTimeFormat,
            ReferenceTimeMismatch,
            NotTimeOrdered,
            TooManyNames,
            CommonFieldOverride,
            TracesEmpty,
            TrailingData,
            InvalidJson,
            PacketHeaderMissing,
            MalformedEventData,
            InvertedAckRange,
            LossTrigger,
            NoRawLength,
            TimeNotFinite,
            RelativeTimeOverflow,
            ClockNoMatches,
            ClockDrift,
            ClockPairOverflow,
            DropTrigger,
            BufferTrigger,
            PacketNoLength,
            PacketNumberSize,
            HeaderSize,
            PacketLengths,
            CryptoNoLength,
            FramesPacketNumbers,
            FramesUnattached,
            H3NoLength,
            StreamNoLength,
            FramesOverflow,
        ] {
            assert!(!k.message().is_empty());
            assert!(!k.rule().is_empty());
        }
    }

    #[test]
    fn rules_cite_the_sections_that_define_them() {
        assert!(WarningKind::MalformedTraceField.rule().contains("§4.3"));
        assert!(
            WarningKind::MalformedEventData
                .rule()
                .contains("multipath-00")
        );
        assert_eq!(WarningKind::RelativeTimeOverflow.rule(), "spec §5.6");
        assert_eq!(
            WarningKind::FramesOverflow.rule(),
            "main-schema-15 §10; quic-events-14 §1.2"
        );
        assert_eq!(
            WarningKind::FramesOverflow.message(),
            "the packet's frame sizes add up to more than its payload (its whole length when it has no segments); the frames past the end are cut"
        );
    }
}
