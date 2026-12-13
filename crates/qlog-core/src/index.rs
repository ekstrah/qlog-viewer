//! The columnar event index (spec §5.5) and the builder that resolves it
//! (spec §5.4 defaults, §5.6 time resolution and ordering).

use std::collections::HashMap;
use std::ops::Range;

use crate::head::{CommonDefaults, EventHead, ReferenceTime, TimeFormat};
use crate::warnings::{WarningKind, Warnings};

/// Name ids are u16. Ids `0..NAME_LIMIT` are real names; [`OTHER_NAMES_ID`]
/// is shared by every further name (spec §5.5).
pub const NAME_LIMIT: usize = 65_535;
pub const OTHER_NAMES_ID: u16 = u16::MAX;
pub const OTHER_NAMES: &str = "(other names)";

/// Group 0 is the default group: events without a `group_id` (spec §3.4).
pub const DEFAULT_GROUP: u32 = 0;

/// Columnar, sorted by resolved time (stable). About 30 bytes per event.
/// Events per main-schema-15 §7; layout per spec §5.5.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct EventIndex {
    /// Resolved time in ms (spec §5.6).
    pub time_ms: Vec<f64>,
    /// Index into [`EventIndex::names`].
    pub name: Vec<u16>,
    /// Index into `Trace::groups`.
    pub group: Vec<u32>,
    /// Meaningful only where the `has_path_id` bit is set.
    pub path_id: Vec<u32>,
    /// Presence bitset: absent is not path 0 (multipath-00 §6).
    pub has_path_id: Vec<u64>,
    /// Byte offset of the event in the file.
    pub offset: Vec<u64>,
    /// Byte length of the event.
    pub len: Vec<u32>,
    pub names: Vec<String>,
}

impl EventIndex {
    pub fn len(&self) -> usize {
        self.time_ms.len()
    }

    pub fn is_empty(&self) -> bool {
        self.time_ms.is_empty()
    }

    pub fn path_id(&self, row: usize) -> Option<u32> {
        let set = self.has_path_id[row / 64] & (1u64 << (row % 64)) != 0;
        set.then(|| self.path_id[row])
    }

    pub fn name(&self, row: usize) -> &str {
        &self.names[self.name[row] as usize]
    }

    /// The event's byte range in the file.
    pub fn span(&self, row: usize) -> Range<usize> {
        let start = self.offset[row] as usize;
        start..start + self.len[row] as usize
    }

    /// Heap bytes held by the columns, for the scale test (spec §10.4).
    pub fn heap_bytes(&self) -> usize {
        use std::mem::size_of;
        self.time_ms.capacity() * size_of::<f64>()
            + self.name.capacity() * size_of::<u16>()
            + self.group.capacity() * size_of::<u32>()
            + self.path_id.capacity() * size_of::<u32>()
            + self.has_path_id.capacity() * size_of::<u64>()
            + self.offset.capacity() * size_of::<u64>()
            + self.len.capacity() * size_of::<u32>()
            + self
                .names
                .iter()
                .map(|n| n.capacity() + size_of::<String>())
                .sum::<usize>()
    }
}

#[derive(Debug, Default)]
struct Interner {
    ids: HashMap<String, u32>,
    strings: Vec<String>,
}

impl Interner {
    fn intern(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.ids.get(s) {
            return id;
        }
        let id = self.strings.len() as u32;
        self.ids.insert(s.to_owned(), id);
        self.strings.push(s.to_owned());
        id
    }
}

/// One event's head fields exactly as logged, before `common_fields` defaults.
#[derive(Debug, Clone)]
struct RawEvent {
    time: Option<f64>,
    time_format: Option<TimeFormat>,
    name: Option<u32>,
    group: Option<u32>,
    path_id: Option<u32>,
    ref_time: Option<u32>,
    has_data: bool,
    malformed: bool,
    offset: u64,
    len: u32,
}

/// Result of [`TraceBuilder::finish`].
#[derive(Debug, Default)]
pub struct Built {
    pub index: EventIndex,
    /// Group strings. Index 0 is the default group: events with no
    /// `group_id` (its string is unused). Any other entry may be `""`: an
    /// explicit empty `group_id`, which is a group of its own
    /// (main-schema-15 §7.3: `GroupID = text`).
    pub groups: Vec<String>,
    /// From `common_fields`, else from the first event that carries one.
    pub reference_time: Option<ReferenceTime>,
}

/// Collects event heads as logged; [`TraceBuilder::finish`] applies the
/// `common_fields` defaults, resolves times and sorts. Deferring this lets
/// `common_fields` come after `events` in a JSON trace (spec §5.2).
#[derive(Debug, Default)]
pub struct TraceBuilder {
    events: Vec<RawEvent>,
    names: Interner,
    groups: Interner,
    ref_times: Vec<ReferenceTime>,
}

impl TraceBuilder {
    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Records a parsed event head and its byte span.
    pub fn push(&mut self, head: &EventHead, offset: u64, len: u32) {
        let ref_time = head.reference_time.as_ref().map(|rt| {
            // Consecutive events usually repeat the same reference_time.
            if self.ref_times.last() != Some(rt) {
                self.ref_times.push(rt.clone());
            }
            (self.ref_times.len() - 1) as u32
        });
        self.events.push(RawEvent {
            time: head.time,
            time_format: head.time_format,
            name: head.name.as_deref().map(|n| self.names.intern(n)),
            group: head.group_id.as_deref().map(|g| self.groups.intern(g)),
            path_id: head.path_id.map(|p| p.0),
            ref_time,
            has_data: head.data.is_some(),
            malformed: false,
            offset,
            len,
        });
    }

    /// Records an event that is not an object or whose head has a field of the
    /// wrong type. It is skipped, but a valid `time` still advances the running
    /// time (spec §5.4).
    pub fn push_malformed(
        &mut self,
        time: Option<f64>,
        time_format: Option<TimeFormat>,
        offset: u64,
        len: u32,
    ) {
        self.events.push(RawEvent {
            time,
            time_format,
            name: None,
            group: None,
            path_id: None,
            ref_time: None,
            has_data: false,
            malformed: true,
            offset,
            len,
        });
    }

    pub fn finish(self, common: &CommonDefaults, warnings: &mut Warnings) -> Built {
        let TraceBuilder {
            events,
            names,
            groups,
            ref_times,
        } = self;
        let mut names = names;
        let mut groups = groups;

        let reference_time = common.reference_time.clone().or_else(|| {
            events
                .iter()
                .find_map(|e| e.ref_time)
                .map(|i| ref_times[i as usize].clone())
        });
        if common
            .reference_time
            .as_ref()
            .is_some_and(|r| r.is_monotonic_with_epoch())
        {
            warnings.add(WarningKind::MonotonicEpoch, None);
        }
        let base_ns = reference_time.as_ref().and_then(|r| r.system_epoch_ns());
        let common_name = common.name.as_deref().map(|n| names.intern(n));
        let common_group = common.group_id.as_deref().map(|g| groups.intern(g));

        // Final ids are assigned in order of first use by a kept event, so
        // names and groups used only by skipped events are dropped.
        const UNSET: u32 = u32::MAX;
        let mut name_map = vec![UNSET; names.strings.len()];
        let mut group_map = vec![UNSET; groups.strings.len()];
        let mut final_names: Vec<String> = Vec::new();
        let mut final_groups: Vec<String> = vec![String::new()];

        let n = events.len();
        let mut time_ms = Vec::with_capacity(n);
        let mut name_col = Vec::with_capacity(n);
        let mut group_col = Vec::with_capacity(n);
        let mut path_col = Vec::with_capacity(n);
        let mut has_path = Vec::with_capacity(n);
        let mut offset_col = Vec::with_capacity(n);
        let mut len_col = Vec::with_capacity(n);

        let mut running = 0.0_f64;
        let mut started = false;
        let mut overflowed = false;
        for ev in &events {
            let off = Some(ev.offset);
            // main-schema-15 §7.5: a field that differs between events must not
            // be in common_fields; the event's own value is still the one used.
            let overrides = (ev.time.zip(common.time)).is_some_and(|(a, b)| a != b)
                || (ev.time_format.zip(common.time_format)).is_some_and(|(a, b)| a != b)
                || (ev.ref_time.zip(common.reference_time.as_ref()))
                    .is_some_and(|(i, c)| ref_times[i as usize] != *c)
                || (ev.name.zip(common_name)).is_some_and(|(a, b)| a != b)
                || (ev.group.zip(common_group)).is_some_and(|(a, b)| a != b)
                || (ev.path_id.zip(common.path_id)).is_some_and(|(a, b)| a != b);
            if overrides {
                warnings.add(WarningKind::CommonFieldOverride, off);
            }
            let mut tf = ev
                .time_format
                .or(common.time_format)
                .unwrap_or(TimeFormat::RelativeToEpoch);
            if tf == TimeFormat::Unknown {
                warnings.add(WarningKind::UnknownTimeFormat, off);
                tf = TimeFormat::RelativeToEpoch;
            }
            let Some(t) = ev.time.or(common.time) else {
                let kind = if ev.malformed {
                    WarningKind::MalformedEvent
                } else {
                    WarningKind::EventMissingTime
                };
                warnings.add(kind, off);
                continue;
            };

            let mut resolved = if tf == TimeFormat::RelativeToPreviousEvent {
                // The first event is relative to the reference time, not a delta.
                if started && t < 0.0 {
                    warnings.add(WarningKind::NotTimeOrdered, off);
                }
                running + t
            } else {
                t
            };

            if let Some(i) = ev.ref_time {
                let rt = &ref_times[i as usize];
                if rt.is_monotonic_with_epoch() {
                    warnings.add(WarningKind::MonotonicEpoch, off);
                }
                // Only times measured from an epoch can be shifted: epoch-based
                // events, and the first event (spec §5.6).
                let measured_from_epoch = tf == TimeFormat::RelativeToEpoch || !started;
                if reference_time.as_ref() != Some(rt) && measured_from_epoch {
                    match (rt.system_epoch_ns(), base_ns) {
                        (Some(e), Some(b)) => resolved += (e - b) as f64 / 1e6,
                        _ => warnings.add(WarningKind::ReferenceTimeMismatch, off),
                    }
                }
            }
            // A non-finite time is skipped but still advances relative time
            // (spec §5.6): later relative events resolve against it, are
            // non-finite too, and are skipped with their own warning, never
            // placed at a guessed time. Epoch-based events do not use `running`.
            running = resolved;
            started = true;
            if !resolved.is_finite() {
                warnings.add(WarningKind::TimeNotFinite, off);
                continue;
            }

            if ev.malformed {
                warnings.add(WarningKind::MalformedEvent, off);
                continue;
            }
            let Some(name) = ev.name.or(common_name) else {
                warnings.add(WarningKind::EventMissingName, off);
                continue;
            };
            if !ev.has_data && !common.has_data {
                warnings.add(WarningKind::EventMissingData, off);
            }

            let name_id = &mut name_map[name as usize];
            if *name_id == UNSET {
                *name_id = if final_names.len() < NAME_LIMIT {
                    final_names.push(std::mem::take(&mut names.strings[name as usize]));
                    (final_names.len() - 1) as u32
                } else {
                    u32::from(OTHER_NAMES_ID)
                };
            }
            if *name_id == u32::from(OTHER_NAMES_ID) {
                overflowed = true;
                warnings.add(WarningKind::TooManyNames, off);
            }
            let group = match ev.group.or(common_group) {
                None => DEFAULT_GROUP,
                Some(g) => {
                    let id = &mut group_map[g as usize];
                    if *id == UNSET {
                        final_groups.push(std::mem::take(&mut groups.strings[g as usize]));
                        *id = (final_groups.len() - 1) as u32;
                    }
                    *id
                }
            };
            let path = ev.path_id.or(common.path_id);

            // -0.0 + 0.0 is 0.0, so total_cmp does not order -0.0 before 0.0.
            time_ms.push(resolved + 0.0);
            name_col.push(*name_id as u16);
            group_col.push(group);
            path_col.push(path.unwrap_or(0));
            has_path.push(path.is_some());
            offset_col.push(ev.offset);
            len_col.push(ev.len);
        }
        drop(events);
        if overflowed {
            final_names.push(OTHER_NAMES.to_owned());
        }

        // Stable sort by resolved time, only when needed (main-schema-15 §7.1).
        if let Some(i) = (1..time_ms.len()).find(|&i| time_ms[i].total_cmp(&time_ms[i - 1]).is_lt())
        {
            warnings.add(WarningKind::NotTimeOrdered, Some(offset_col[i]));
            let mut perm: Vec<u32> = (0..time_ms.len() as u32).collect();
            perm.sort_by(|&a, &b| time_ms[a as usize].total_cmp(&time_ms[b as usize]));
            time_ms = permute(&time_ms, &perm);
            name_col = permute(&name_col, &perm);
            group_col = permute(&group_col, &perm);
            path_col = permute(&path_col, &perm);
            has_path = permute(&has_path, &perm);
            offset_col = permute(&offset_col, &perm);
            len_col = permute(&len_col, &perm);
        }

        let mut has_path_id = vec![0u64; has_path.len().div_ceil(64)];
        for (row, _) in has_path.iter().enumerate().filter(|(_, set)| **set) {
            has_path_id[row / 64] |= 1u64 << (row % 64);
        }

        let mut index = EventIndex {
            time_ms,
            name: name_col,
            group: group_col,
            path_id: path_col,
            has_path_id,
            offset: offset_col,
            len: len_col,
            names: final_names,
        };
        index.time_ms.shrink_to_fit();
        index.name.shrink_to_fit();
        index.group.shrink_to_fit();
        index.path_id.shrink_to_fit();
        index.offset.shrink_to_fit();
        index.len.shrink_to_fit();
        Built {
            index,
            groups: final_groups,
            reference_time,
        }
    }
}

fn permute<T: Copy>(v: &[T], perm: &[u32]) -> Vec<T> {
    perm.iter().map(|&i| v[i as usize]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::head::Text;
    use crate::num::Uint32;
    use std::borrow::Cow;

    fn head(time: Option<f64>, name: Option<&'static str>) -> EventHead<'static> {
        EventHead {
            time,
            name: name.map(|n| Text(Cow::Borrowed(n))),
            data: Some(serde::de::IgnoredAny),
            ..Default::default()
        }
    }

    fn build(heads: &[EventHead<'static>], common: &CommonDefaults) -> (Built, Warnings) {
        let mut b = TraceBuilder::default();
        for (i, h) in heads.iter().enumerate() {
            b.push(h, i as u64 * 100, 10);
        }
        let mut w = Warnings::default();
        (b.finish(common, &mut w), w)
    }

    #[test]
    fn epoch_times_are_kept_and_columns_filled() {
        let (b, w) = build(
            &[head(Some(1.0), Some("a")), head(Some(2.5), Some("b"))],
            &Default::default(),
        );
        assert!(w.is_empty());
        assert_eq!(b.index.time_ms, vec![1.0, 2.5]);
        assert_eq!(b.index.name(0), "a");
        assert_eq!(b.index.name(1), "b");
        assert_eq!(b.index.span(1), 100..110);
        assert_eq!(b.index.path_id(0), None);
        assert_eq!(b.groups, vec![String::new()]);
        assert_eq!(b.index.group, vec![DEFAULT_GROUP, DEFAULT_GROUP]);
    }

    #[test]
    fn relative_to_previous_starts_at_zero_and_accumulates() {
        // main-schema-15 Figure 19 resolves to the Figure 18 times.
        let common = CommonDefaults {
            time_format: Some(TimeFormat::RelativeToPreviousEvent),
            ..Default::default()
        };
        let heads =
            [1553986553572.0, 5.0, 10.0, 10.0].map(|t| head(Some(t), Some("quic:packet_received")));
        let (b, w) = build(&heads, &common);
        assert!(w.is_empty());
        assert_eq!(
            b.index.time_ms,
            vec![
                1553986553572.0,
                1553986553577.0,
                1553986553587.0,
                1553986553597.0
            ]
        );
    }

    #[test]
    fn mixed_and_unknown_time_formats_resolve_per_event() {
        let mut h1 = head(Some(10.0), Some("a"));
        h1.time_format = Some(TimeFormat::RelativeToEpoch);
        let mut h2 = head(Some(5.0), Some("b"));
        h2.time_format = Some(TimeFormat::RelativeToPreviousEvent);
        let mut h3 = head(Some(20.0), Some("c"));
        h3.time_format = Some(TimeFormat::Unknown);
        let (b, w) = build(&[h1, h2, h3], &Default::default());
        assert_eq!(b.index.time_ms, vec![10.0, 15.0, 20.0]);
        assert_eq!(w.count(WarningKind::UnknownTimeFormat), 1);
    }

    #[test]
    fn skipped_events_still_advance_relative_time() {
        let common = CommonDefaults {
            time_format: Some(TimeFormat::RelativeToPreviousEvent),
            ..Default::default()
        };
        let mut b = TraceBuilder::default();
        b.push(&head(Some(100.0), Some("a")), 0, 1);
        b.push(&head(Some(5.0), None), 10, 1); // no name: skipped, advances
        b.push_malformed(Some(5.0), None, 20, 1); // malformed with time: skipped, advances
        b.push_malformed(None, None, 30, 1); // malformed, no time: skipped
        b.push(&head(None, Some("x")), 40, 1); // no time: skipped
        b.push(&head(Some(1.0), Some("b")), 50, 1);
        let mut w = Warnings::default();
        let built = b.finish(&common, &mut w);
        assert_eq!(built.index.time_ms, vec![100.0, 111.0]);
        assert_eq!(built.index.offset, vec![0, 50]);
        assert_eq!(w.count(WarningKind::EventMissingName), 1);
        assert_eq!(w.count(WarningKind::MalformedEvent), 2);
        assert_eq!(w.count(WarningKind::EventMissingTime), 1);
        // "x" was only used by a skipped event, so it is not in the name table.
        assert_eq!(built.index.names, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn non_finite_resolved_times_are_skipped() {
        let common = CommonDefaults {
            time_format: Some(TimeFormat::RelativeToPreviousEvent),
            ..Default::default()
        };
        let (b, w) = build(
            &[
                head(Some(1.0), Some("a")),
                head(Some(1e308), Some("a")),
                head(Some(1e308), Some("a")), // 1e308 + 1e308 overflows to inf
                head(Some(0.0), Some("a")),
                head(Some(2.0), Some("a")),
            ],
            &common,
        );
        assert!(b.index.time_ms.iter().all(|t| t.is_finite()));
        // After the overflow every later relative event resolves against inf.
        assert_eq!(b.index.time_ms, vec![1.0, 1e308]);
        assert_eq!(w.count(WarningKind::TimeNotFinite), 3);
    }

    #[test]
    fn common_fields_supply_missing_head_fields() {
        let common = CommonDefaults {
            name: Some("quic:packet_sent".into()),
            has_data: true,
            group_id: Some("conn".into()),
            path_id: Some(3),
            ..Default::default()
        };
        let mut own = head(Some(2.0), None);
        own.data = None;
        own.group_id = Some(Text(Cow::Borrowed("other")));
        own.path_id = Some(Uint32(0));
        let (b, w) = build(&[head(Some(1.0), None), own], &common);
        assert_eq!(w.total(), 1, "{w:?}"); // the override of group and path
        assert_eq!(w.count(WarningKind::CommonFieldOverride), 1);
        assert_eq!(b.index.name(0), "quic:packet_sent");
        assert_eq!(
            b.groups,
            vec!["".to_string(), "conn".into(), "other".into()]
        );
        assert_eq!(b.index.group, vec![1, 2]);
        assert_eq!(b.index.path_id(0), Some(3));
        assert_eq!(b.index.path_id(1), Some(0));
    }

    #[test]
    fn explicit_empty_group_id_is_its_own_group() {
        // main-schema-15 §7.3: GroupID is text, so "" is a value, not "no group".
        let mut empty = head(Some(2.0), Some("b"));
        empty.group_id = Some(Text(Cow::Borrowed("")));
        let (b, w) = build(&[head(Some(1.0), Some("a")), empty], &Default::default());
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(b.groups, vec![String::new(), String::new()]);
        assert_eq!(b.index.group, vec![0, 1]);
    }

    #[test]
    fn missing_data_is_kept_with_a_warning() {
        let mut h = head(Some(1.0), Some("a"));
        h.data = None;
        let (b, w) = build(&[h], &Default::default());
        assert_eq!(b.index.len(), 1);
        assert_eq!(w.count(WarningKind::EventMissingData), 1);
    }

    #[test]
    fn out_of_order_events_get_a_stable_sort_and_one_warning() {
        let mut heads = [
            head(Some(5.0), Some("a")),
            head(Some(1.0), Some("b")),
            head(Some(5.0), Some("c")),
            head(Some(1.0), Some("d")),
        ];
        heads[0].path_id = Some(Uint32(0));
        heads[1].path_id = Some(Uint32(7));
        let (b, w) = build(&heads, &Default::default());
        assert_eq!(b.index.time_ms, vec![1.0, 1.0, 5.0, 5.0]);
        let names: Vec<_> = (0..4).map(|r| b.index.name(r)).collect();
        assert_eq!(names, vec!["b", "d", "a", "c"]);
        assert_eq!(b.index.offset, vec![100, 300, 0, 200]);
        // The path_id column and its presence bits move with their events.
        let paths: Vec<_> = (0..4).map(|r| b.index.path_id(r)).collect();
        assert_eq!(paths, vec![Some(7), None, Some(0), None]);
        assert_eq!(w.count(WarningKind::NotTimeOrdered), 1);
    }

    #[test]
    fn negative_delta_is_warned() {
        let common = CommonDefaults {
            time_format: Some(TimeFormat::RelativeToPreviousEvent),
            ..Default::default()
        };
        let (b, w) = build(
            &[head(Some(10.0), Some("a")), head(Some(-2.0), Some("b"))],
            &common,
        );
        assert_eq!(b.index.time_ms, vec![8.0, 10.0]);
        assert_eq!(w.count(WarningKind::NotTimeOrdered), 2); // the delta, and the sort
    }

    #[test]
    fn negative_first_event_is_not_a_delta() {
        // main-schema-15 §7.1: the first event is relative to the reference
        // time, so it has no previous event to be out of order with.
        let common = CommonDefaults {
            time_format: Some(TimeFormat::RelativeToPreviousEvent),
            ..Default::default()
        };
        let (b, w) = build(
            &[head(Some(-5.0), Some("a")), head(Some(2.0), Some("b"))],
            &common,
        );
        assert_eq!(b.index.time_ms, vec![-5.0, -3.0]);
        assert!(w.is_empty(), "{w:?}");
    }

    fn rt(clock: &str, epoch: &str) -> ReferenceTime {
        ReferenceTime {
            clock_type: clock.into(),
            epoch: epoch.into(),
            wall_clock_time: None,
        }
    }

    #[test]
    fn per_event_reference_time_is_shifted_onto_the_trace_base() {
        let common = CommonDefaults {
            reference_time: Some(rt("system", "2019-03-29T22:55:53.572Z")),
            ..Default::default()
        };
        let mut h = head(Some(2.0), Some("a"));
        h.reference_time = Some(rt("system", "2019-03-29T22:55:53.672Z")); // +100 ms
        let (b, w) = build(&[h], &common);
        // The event's reference_time differs from common_fields' (§7.5).
        assert_eq!(w.count(WarningKind::CommonFieldOverride), 1);
        assert_eq!(w.total(), 1, "{w:?}");
        assert_eq!(b.index.time_ms, vec![102.0]);
    }

    #[test]
    fn trace_reference_time_falls_back_to_the_first_event_carrying_one() {
        let mut h1 = head(Some(2.0), Some("a"));
        h1.reference_time = Some(rt("system", "2019-03-29T22:55:53.572Z"));
        let mut h2 = head(Some(7.0), Some("b"));
        h2.reference_time = Some(rt("system", "2019-03-29T22:55:53.572Z"));
        let (b, w) = build(&[h1, h2], &Default::default());
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(b.reference_time.unwrap().epoch, "2019-03-29T22:55:53.572Z");
        assert_eq!(b.index.time_ms, vec![2.0, 7.0]);
    }

    #[test]
    fn unconvertible_reference_time_is_left_as_logged_with_a_warning() {
        let common = CommonDefaults {
            reference_time: Some(rt("system", "2019-03-29T22:55:53.572Z")),
            ..Default::default()
        };
        let mut h = head(Some(2.0), Some("a"));
        h.reference_time = Some(rt("monotonic", "unknown"));
        let (b, w) = build(&[h], &common);
        assert_eq!(b.index.time_ms, vec![2.0]);
        assert_eq!(w.count(WarningKind::ReferenceTimeMismatch), 1);
    }

    #[test]
    fn relative_deltas_are_never_shifted_except_the_first_event() {
        let common = CommonDefaults {
            time_format: Some(TimeFormat::RelativeToPreviousEvent),
            reference_time: Some(rt("system", "2019-03-29T22:55:53.572Z")),
            ..Default::default()
        };
        let other = rt("system", "2019-03-29T22:55:53.582Z"); // +10 ms
        let mut h1 = head(Some(1.0), Some("a"));
        h1.reference_time = Some(other.clone());
        let mut h2 = head(Some(1.0), Some("b"));
        h2.reference_time = Some(other);
        let (b, w) = build(&[h1, h2], &common);
        assert_eq!(w.count(WarningKind::CommonFieldOverride), 2);
        assert_eq!(w.total(), 2, "{w:?}");
        assert_eq!(b.index.time_ms, vec![11.0, 12.0]);
    }

    #[test]
    fn monotonic_clock_with_an_epoch_is_warned() {
        let common = CommonDefaults {
            reference_time: Some(rt("monotonic", "2024-10-10T10:10:10.000Z")),
            ..Default::default()
        };
        let (_, w) = build(&[head(Some(1.0), Some("a"))], &common);
        assert_eq!(w.count(WarningKind::MonotonicEpoch), 1);
    }

    #[test]
    fn name_overflow_shares_one_id() {
        let mut b = TraceBuilder::default();
        let names: Vec<String> = (0..NAME_LIMIT + 2).map(|i| format!("ns:e{i}")).collect();
        for (i, n) in names.iter().enumerate() {
            let h = EventHead {
                time: Some(i as f64),
                name: Some(Text(Cow::Borrowed(n.as_str()))),
                data: Some(serde::de::IgnoredAny),
                ..Default::default()
            };
            b.push(&h, i as u64, 1);
        }
        let mut w = Warnings::default();
        let built = b.finish(&Default::default(), &mut w);
        assert_eq!(built.index.names.len(), NAME_LIMIT + 1);
        assert_eq!(built.index.names.last().unwrap(), OTHER_NAMES);
        assert_eq!(built.index.name[NAME_LIMIT], OTHER_NAMES_ID);
        assert_eq!(built.index.name(NAME_LIMIT + 1), OTHER_NAMES);
        assert_eq!(
            built.index.name(NAME_LIMIT - 1),
            format!("ns:e{}", NAME_LIMIT - 1)
        );
        assert_eq!(w.count(WarningKind::TooManyNames), 2);
    }

    #[test]
    fn path_id_bitset_spans_words() {
        let mut b = TraceBuilder::default();
        for i in 0..130u32 {
            let mut h = head(Some(f64::from(i)), Some("a"));
            if i % 2 == 0 {
                h.path_id = Some(Uint32(i));
            }
            b.push(&h, u64::from(i), 1);
        }
        let built = b.finish(&Default::default(), &mut Warnings::default());
        assert_eq!(built.index.has_path_id.len(), 3);
        assert_eq!(built.index.path_id(128), Some(128));
        assert_eq!(built.index.path_id(129), None);
        assert_eq!(built.index.path_id(0), Some(0));
    }

    #[test]
    fn an_event_that_differs_from_common_fields_is_warned_once() {
        let common = CommonDefaults {
            group_id: Some("a".into()),
            path_id: Some(1),
            reference_time: Some(rt("system", "2019-03-29T22:55:53.572Z")),
            ..Default::default()
        };
        let a = head(Some(1.0), Some("n"));
        let mut b_ = head(Some(2.0), Some("n"));
        b_.group_id = Some(Text(Cow::Borrowed("a")));
        let mut c = head(Some(3.0), Some("n"));
        c.group_id = Some(Text(Cow::Borrowed("b")));
        let mut d = head(Some(4.0), Some("n"));
        d.path_id = Some(Uint32(2));
        d.group_id = Some(Text(Cow::Borrowed("b")));
        let (built, w) = build(&[a, b_, c, d], &common);
        assert_eq!(w.count(WarningKind::CommonFieldOverride), 2);
        assert_eq!(w.total(), 2);
        assert_eq!(built.groups, vec!["".to_string(), "a".into(), "b".into()]);
        assert_eq!(built.index.group, vec![1, 1, 2, 2]);
        assert_eq!(built.index.path_id(0), Some(1));
        assert_eq!(built.index.path_id(3), Some(2));
    }

    #[test]
    fn time_name_and_time_format_overrides_are_warned() {
        // main-schema-15 §7.5, for the fields the test above does not cover.
        let common = CommonDefaults {
            time: Some(5.0),
            name: Some("n".into()),
            time_format: Some(TimeFormat::RelativeToEpoch),
            ..Default::default()
        };
        let mut same = head(Some(5.0), Some("n"));
        same.time_format = Some(TimeFormat::RelativeToEpoch);
        let name = head(None, Some("m"));
        let time = head(Some(6.0), None);
        let mut format = head(None, None);
        format.time_format = Some(TimeFormat::RelativeToPreviousEvent);
        let (built, w) = build(&[same, name, time, format], &common);
        assert_eq!(w.count(WarningKind::CommonFieldOverride), 3);
        assert_eq!(w.total(), 3);
        assert_eq!(built.index.time_ms, vec![5.0, 5.0, 6.0, 11.0]);
    }

    #[test]
    fn negative_zero_is_not_out_of_order() {
        // main-schema-15 §7.1: equal times keep the logged order.
        let (b, w) = build(
            &[head(Some(0.0), Some("a")), head(Some(-0.0), Some("b"))],
            &Default::default(),
        );
        assert_eq!(w.count(WarningKind::NotTimeOrdered), 0);
        assert_eq!(b.index.offset, vec![0, 100]);
        assert!(
            b.index
                .time_ms
                .iter()
                .all(|t| *t == 0.0 && t.is_sign_positive())
        );
    }
}
