//! Sequence diagram data (spec §6.4): the client and server lanes, packets
//! matched across two traces, and the clock alignment between them.

use crate::head::ReferenceTime;
use crate::index::DEFAULT_GROUP;
use crate::trace::{Trace, VantagePoint, VantagePointFlow, VantagePointType};
use crate::warnings::{WarningKind, Warnings};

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

/// How θ was chosen (spec §6.4, "Choosing θ", steps 1 to 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// Step 1: θ_epoch, which lies in [θ_min, θ_max].
    Epoch,
    /// Step 2: the midpoint of [θ_min, θ_max].
    Midpoint,
    /// Step 3: only one direction has matches; θ_epoch.
    EpochOneDirection,
    /// Step 3: only one direction has matches and there is no θ_epoch; the
    /// one bound there is.
    Bound,
    /// Step 4: no matches; θ_epoch.
    EpochNoMatches,
    /// Step 4: no matches and no θ_epoch; 0.
    NoMatches,
    /// Step 5: θ_min > θ_max (clock drift); the midpoint.
    Drift,
}

impl Method {
    /// What the view shows next to θ.
    pub fn describe(self) -> &'static str {
        match self {
            Method::Epoch => "reference_time epochs, inside the range the matched packets allow",
            Method::Midpoint => "midpoint of the range the matched packets allow",
            Method::EpochOneDirection => {
                "reference_time epochs; packets matched in one direction only"
            }
            Method::Bound => "the one bound the matched packets give (one direction only)",
            Method::EpochNoMatches => "reference_time epochs; no packets matched",
            Method::NoMatches => "none: no packets matched and no epochs, so 0",
            Method::Drift => "midpoint of an empty range: the clocks drift",
        }
    }
}

/// The clock alignment of a merged pair (spec §6.4). θ converts server time
/// to client time: `t_client = t_server − θ`. All values are in ms, on the
/// resolved times of spec §5.6 (each trace's own reference time), never the
/// display times.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Alignment {
    pub theta: f64,
    /// The largest `send_server − recv_client` over server→client matches.
    pub theta_min: Option<f64>,
    /// The smallest `recv_server − send_client` over client→server matches.
    pub theta_max: Option<f64>,
    /// `epoch_client − epoch_server`, when both are system clocks with
    /// RFC 3339 epochs.
    pub theta_epoch: Option<f64>,
    pub method: Method,
}

/// `epoch_client − epoch_server` in ms (spec §6.4, step 1), when both
/// reference times have `clock_type` `"system"` and an RFC 3339 epoch
/// (main-schema-15 §7.1, Figure 16).
pub fn theta_epoch(client: Option<&ReferenceTime>, server: Option<&ReferenceTime>) -> Option<f64> {
    let c = client?.system_epoch_ns()?;
    let s = server?.system_epoch_ns()?;
    Some((c - s) as f64 / 1e6)
}

/// Chooses θ (spec §6.4). `c2s` holds (client send, server receive) of
/// each matched client→server packet, `s2c` (server send, client receive) of
/// each matched server→client packet. Each client→server match gives
/// θ ≤ `recv_server − send_client`, each server→client match gives
/// θ ≥ `send_server − recv_client`. A pair whose difference overflows is left
/// out, with a warning.
pub fn align(
    c2s: &[(f64, f64)],
    s2c: &[(f64, f64)],
    theta_epoch: Option<f64>,
    warnings: &mut Warnings,
) -> Alignment {
    let mut bound =
        |pairs: &[(f64, f64)], diff: fn(f64, f64) -> f64, tighter: fn(f64, f64) -> f64| {
            let mut out: Option<f64> = None;
            for &(send, recv) in pairs {
                let d = diff(send, recv);
                if d.is_finite() {
                    out = Some(out.map_or(d, |o| tighter(o, d)));
                } else {
                    warnings.add(WarningKind::ClockPairOverflow, None);
                }
            }
            out
        };
    let theta_max = bound(c2s, |send, recv| recv - send, f64::min);
    let theta_min = bound(s2c, |send, recv| send - recv, f64::max);
    // Halves first: the sum of two large finite bounds can overflow.
    let mid = |lo: f64, hi: f64| lo / 2.0 + hi / 2.0;
    let (theta, method) = match (theta_min, theta_max, theta_epoch) {
        (Some(lo), Some(hi), _) if lo > hi => {
            warnings.add(WarningKind::ClockDrift, None);
            (mid(lo, hi), Method::Drift)
        }
        (Some(lo), Some(hi), Some(e)) if lo <= e && e <= hi => (e, Method::Epoch),
        (Some(lo), Some(hi), _) => (mid(lo, hi), Method::Midpoint),
        (Some(_), None, Some(e)) | (None, Some(_), Some(e)) => (e, Method::EpochOneDirection),
        (Some(b), None, None) | (None, Some(b), None) => (b, Method::Bound),
        (None, None, Some(e)) => {
            warnings.add(WarningKind::ClockNoMatches, None);
            (e, Method::EpochNoMatches)
        }
        (None, None, None) => {
            warnings.add(WarningKind::ClockNoMatches, None);
            (0.0, Method::NoMatches)
        }
    };
    Alignment {
        theta,
        theta_min,
        theta_max,
        theta_epoch,
        method,
    }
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

    /// (send, receive) times of matched packets.
    type Pairs = Vec<(f64, f64)>;

    /// Matched pairs for a server clock θ ahead of the client's
    /// (`t_server = t_client + θ`): client→server packets with one-way
    /// delays `up`, server→client packets with one-way delays `down`.
    fn pairs(theta: f64, up: &[f64], down: &[f64]) -> (Pairs, Pairs) {
        let c2s = up
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let send = 10.0 * i as f64;
                (send, send + d + theta)
            })
            .collect();
        let s2c = down
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let send = 5.0 + 10.0 * i as f64 + theta;
                (send, send - theta + d)
            })
            .collect();
        (c2s, s2c)
    }

    #[test]
    fn a_known_theta_is_recovered_within_the_feasible_range() {
        // Equal smallest delays each way: the midpoint is θ itself (spec §6.4, step 2).
        let (up, down) = pairs(1234.5, &[0.8, 0.5, 1.2], &[0.6, 0.5, 0.9]);
        let mut w = Warnings::default();
        let a = align(&up, &down, None, &mut w);
        assert_eq!(a.method, Method::Midpoint);
        assert_eq!((a.theta_min, a.theta_max), (Some(1234.0), Some(1235.0)));
        assert_eq!(a.theta, 1234.5);
        assert!(w.is_empty(), "{w:?}");
        // Unequal delays: the estimate is off by half the difference, and
        // both it and the true θ stay inside [θ_min, θ_max].
        let (up, down) = pairs(-40.25, &[0.2, 3.0], &[1.0, 2.0]);
        let a = align(&up, &down, None, &mut w);
        let (lo, hi) = (a.theta_min.unwrap(), a.theta_max.unwrap());
        assert!(lo <= -40.25 && -40.25 <= hi, "{a:?}");
        assert!(lo <= a.theta && a.theta <= hi, "{a:?}");
        assert!((a.theta - (-40.25 - 0.4)).abs() < 1e-9, "{a:?}");
    }

    #[test]
    fn the_epoch_difference_is_used_when_it_is_feasible() {
        let (up, down) = pairs(1234.5, &[0.2, 3.0], &[1.0, 2.0]);
        let mut w = Warnings::default();
        // Step 1: θ_epoch inside [θ_min, θ_max] is exact for one host.
        let a = align(&up, &down, Some(1234.5), &mut w);
        assert_eq!((a.method, a.theta), (Method::Epoch, 1234.5));
        assert_eq!(a.theta_epoch, Some(1234.5));
        // Outside the range: step 2, the midpoint.
        let a = align(&up, &down, Some(1240.0), &mut w);
        assert_eq!(a.method, Method::Midpoint);
        assert!((a.theta - (1234.5 - 0.4)).abs() < 1e-9, "{a:?}");
        assert!(w.is_empty(), "{w:?}");
    }

    #[test]
    fn one_direction_uses_the_epoch_or_its_one_bound() {
        let (up, down) = pairs(7.0, &[0.5, 0.25], &[0.75]);
        let mut w = Warnings::default();
        // Step 3.
        let a = align(&up, &[], None, &mut w);
        assert_eq!((a.method, a.theta), (Method::Bound, 7.25));
        assert_eq!((a.theta_min, a.theta_max), (None, Some(7.25)));
        let a = align(&[], &down, None, &mut w);
        assert_eq!((a.method, a.theta), (Method::Bound, 6.25));
        assert_eq!((a.theta_min, a.theta_max), (Some(6.25), None));
        let a = align(&up, &[], Some(7.0), &mut w);
        assert_eq!((a.method, a.theta), (Method::EpochOneDirection, 7.0));
        let a = align(&[], &down, Some(7.0), &mut w);
        assert_eq!((a.method, a.theta), (Method::EpochOneDirection, 7.0));
        assert!(w.is_empty(), "{w:?}");
    }

    #[test]
    fn no_matches_use_the_epoch_or_zero_with_a_warning() {
        // Step 4.
        let mut w = Warnings::default();
        let a = align(&[], &[], Some(-5.505), &mut w);
        assert_eq!((a.method, a.theta), (Method::EpochNoMatches, -5.505));
        assert_eq!(w.count(WarningKind::ClockNoMatches), 1);
        let mut w = Warnings::default();
        let a = align(&[], &[], None, &mut w);
        assert_eq!((a.method, a.theta), (Method::NoMatches, 0.0));
        assert_eq!(
            (a.theta_min, a.theta_max, a.theta_epoch),
            (None, None, None)
        );
        assert_eq!(w.count(WarningKind::ClockNoMatches), 1);
        assert_eq!(w.total(), 1);
    }

    #[test]
    fn drift_still_uses_the_midpoint_with_a_warning() {
        // Step 5: θ ≤ 1 from the first pair, θ ≥ 5 from the second.
        let mut w = Warnings::default();
        let a = align(&[(0.0, 1.0)], &[(10.0, 5.0)], Some(3.0), &mut w);
        assert_eq!((a.theta_min, a.theta_max), (Some(5.0), Some(1.0)));
        assert_eq!((a.method, a.theta), (Method::Drift, 3.0));
        assert_eq!(w.count(WarningKind::ClockDrift), 1);
        assert_eq!(w.total(), 1);
    }

    #[test]
    fn overflowing_pairs_are_left_out_with_a_warning() {
        let mut w = Warnings::default();
        let a = align(
            &[(-1e308, 1e308), (0.0, 2.0)],
            &[(1e308, -1e308)],
            None,
            &mut w,
        );
        assert_eq!((a.theta_min, a.theta_max), (None, Some(2.0)));
        assert_eq!((a.method, a.theta), (Method::Bound, 2.0));
        assert_eq!(w.count(WarningKind::ClockPairOverflow), 2);
        // Large finite bounds: the midpoint does not overflow.
        let a = align(&[(0.0, 1.5e308)], &[(1.4e308, 0.0)], None, &mut w);
        assert_eq!(a.method, Method::Midpoint);
        assert!(a.theta.is_finite() && a.theta > 1.4e308, "{a:?}");
    }

    #[test]
    fn theta_epoch_needs_two_system_clocks_with_dates() {
        let rt = |clock: &str, epoch: &str| ReferenceTime {
            clock_type: clock.into(),
            epoch: epoch.into(),
            wall_clock_time: None,
        };
        // The picoquic single-path pair (tests/fixtures/picoquic).
        let client = rt("system", "1970-01-27T14:36:06.888052Z");
        let server = rt("system", "1970-01-27T14:36:06.893557Z");
        assert_eq!(theta_epoch(Some(&client), Some(&server)), Some(-5.505));
        assert_eq!(theta_epoch(Some(&server), Some(&client)), Some(5.505));
        assert_eq!(theta_epoch(Some(&client), None), None);
        let unknown = rt("system", "unknown");
        assert_eq!(theta_epoch(Some(&client), Some(&unknown)), None);
        let monotonic = rt("monotonic", "unknown");
        assert_eq!(theta_epoch(Some(&monotonic), Some(&client)), None);
    }
}
