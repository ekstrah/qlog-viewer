//! Sequence diagram data (spec §6.4): the client and server lanes, packets
//! matched across two traces, and the clock alignment between them.

use crate::index::DEFAULT_GROUP;
use crate::trace::{Trace, VantagePoint, VantagePointFlow, VantagePointType};

/// A lane of the diagram: the client on the left, the server on the right
/// (spec §6.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    Client,
    Server,
}

impl Side {
    /// The lane's index, left to right: 0 for the client, 1 for the server.
    pub fn lane(self) -> usize {
        match self {
            Side::Client => 0,
            Side::Server => 1,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Side::Client => "client",
            Side::Server => "server",
        }
    }
}

/// The lane a trace belongs on, from its vantage point (main-schema-15 §6,
/// Figure 12). A `network` trace follows its `flow`: with flow `client` a
/// "packet sent" goes towards the server, so it sits on the client lane.
/// `None` when the user has to pick (spec §6.4): no `vantage_point` (it is
/// optional), type `unknown` or a value the draft does not define, or type
/// `network` with `flow` absent, `unknown` or undefined.
pub fn side_of(vp: Option<&VantagePoint>) -> Option<Side> {
    let vp = vp?;
    match (vp.kind, vp.flow) {
        (VantagePointType::Client, _) => Some(Side::Client),
        (VantagePointType::Server, _) => Some(Side::Server),
        (VantagePointType::Network, Some(VantagePointFlow::Client)) => Some(Side::Client),
        (VantagePointType::Network, Some(VantagePointFlow::Server)) => Some(Side::Server),
        _ => None,
    }
}

/// Whether the viewer suggests merging group `ga` of trace `a` with group
/// `gb` of trace `b` (spec §6.4): equal `group_id` and opposite vantage point
/// types, one `client` and one `server`. Two default groups (events without
/// a `group_id`) count as equal; a default group never equals a named one,
/// and an explicit empty `group_id` is a name (main-schema-15 §7.3).
pub fn suggested_pair(a: &Trace, ga: u32, b: &Trace, gb: u32) -> bool {
    let same_group = match (ga == DEFAULT_GROUP, gb == DEFAULT_GROUP) {
        (true, true) => true,
        (false, false) => {
            let name = |t: &Trace, g: u32| t.groups.get(g as usize).cloned();
            matches!((name(a, ga), name(b, gb)), (Some(x), Some(y)) if x == y)
        }
        _ => false,
    };
    let kind = |t: &Trace| t.meta.vantage_point.as_ref().map(|v| v.kind);
    let opposite = matches!(
        (kind(a), kind(b)),
        (
            Some(VantagePointType::Client),
            Some(VantagePointType::Server)
        ) | (
            Some(VantagePointType::Server),
            Some(VantagePointType::Client)
        )
    );
    same_group && opposite
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LoadedFile, TraceEntry, load_bytes};

    const HEADER: &str = r#""file_schema": "urn:ietf:params:qlog:file:contained", "serialization_format": "application/qlog+json""#;

    /// A file with one trace per entry of `traces`: (vantage_point JSON or
    /// "", group_id of its one event: None writes no key, Some("") an explicit
    /// empty one).
    fn file(traces: &[(&str, Option<&str>)]) -> LoadedFile {
        let traces: Vec<String> = traces
            .iter()
            .map(|(vp, group)| {
                let vp = if vp.is_empty() {
                    String::new()
                } else {
                    format!(r#""vantage_point": {vp}, "#)
                };
                let group = match group {
                    None => String::new(),
                    Some(g) => format!(r#""group_id": "{g}", "#),
                };
                format!(
                    r#"{{{vp}"event_schemas": ["urn:ietf:params:qlog:events:quic"], "events": [{{"time": 1, {group}"name": "quic:a", "data": {{}}}}]}}"#
                )
            })
            .collect();
        let s = format!(r#"{{{HEADER}, "traces": [{}]}}"#, traces.join(","));
        load_bytes(s.into_bytes()).unwrap()
    }

    fn trace(f: &LoadedFile, i: usize) -> &Trace {
        match &f.traces[i] {
            TraceEntry::Trace(t) => t,
            TraceEntry::Error(_) => panic!("TraceError"),
        }
    }

    fn vp(json: &str) -> VantagePoint {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn sides_come_from_the_vantage_point_type_and_flow() {
        // main-schema-15 §6, Figure 12.
        let side = |json: &str| side_of(Some(&vp(json)));
        assert_eq!(side(r#"{"type": "client"}"#), Some(Side::Client));
        assert_eq!(side(r#"{"type": "server"}"#), Some(Side::Server));
        // flow is only needed for network traces.
        assert_eq!(
            side(r#"{"type": "server", "flow": "client"}"#),
            Some(Side::Server)
        );
        assert_eq!(
            side(r#"{"type": "network", "flow": "client"}"#),
            Some(Side::Client)
        );
        assert_eq!(
            side(r#"{"type": "network", "flow": "server"}"#),
            Some(Side::Server)
        );
        // The user picks the side for these (spec §6.4).
        assert_eq!(side(r#"{"type": "network"}"#), None);
        assert_eq!(side(r#"{"type": "network", "flow": "unknown"}"#), None);
        assert_eq!(side(r#"{"type": "network", "flow": "sideways"}"#), None);
        assert_eq!(side(r#"{"type": "unknown"}"#), None);
        assert_eq!(side(r#"{"type": "satellite"}"#), None);
        assert_eq!(side_of(None), None);
        assert_eq!((Side::Client.lane(), Side::Server.lane()), (0, 1));
    }

    #[test]
    fn pairs_are_suggested_for_equal_groups_and_opposite_types() {
        let f = file(&[
            (r#"{"type": "client"}"#, None),                    // 0
            (r#"{"type": "server"}"#, None),                    // 1
            (r#"{"type": "server"}"#, Some("abc")),             // 2
            (r#"{"type": "client"}"#, Some("abc")),             // 3
            (r#"{"type": "client"}"#, None),                    // 4
            (r#"{"type": "network", "flow": "server"}"#, None), // 5
            ("", None),                                         // 6
            (r#"{"type": "server"}"#, Some("abd")),             // 7
            (r#"{"type": "server"}"#, Some("")),                // 8
            (r#"{"type": "client"}"#, Some("")),                // 9
        ]);
        let t = |i| trace(&f, i);
        // The group of trace i's one event.
        let g = |i: usize| t(i).events.group[0];
        let pair = |a: usize, b: usize| suggested_pair(t(a), g(a), t(b), g(b));
        // Both without group_id: the default group on both sides.
        assert!(pair(0, 1) && pair(1, 0));
        assert!(pair(3, 2));
        // Same type.
        assert!(!pair(0, 4));
        // Default group and a named one.
        assert!(!pair(0, 2));
        // Different names.
        assert!(!pair(3, 7));
        // A network trace is not of an opposite type, whatever its flow.
        assert!(!pair(0, 5));
        // No vantage point.
        assert!(!pair(6, 1));
        // An explicit empty group_id is a name: it pairs with another one...
        assert!(pair(8, 9) && pair(9, 8));
        // ...and never with the default group.
        assert!(!pair(0, 8) && !pair(8, 0));
        assert!(!pair(9, 1) && !pair(1, 9));
    }
}
