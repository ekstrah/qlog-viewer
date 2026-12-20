//! Synthetic, schema-valid qlog of a requested size, for the scale test and
//! manual checks (spec §10.4). Events follow quic-events-14 §5.5, §5.6, §7.2
//! and h3-events-14 §3.5.

use std::fmt::Write as _;
use std::io::{self, Write};

use crate::file::Format;

/// What a synthetic file repeats, one event every 10 µs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mix {
    /// A sent packet with 1200 bytes of stream 0, a received ACK and a
    /// metrics update.
    Congestion,
    /// A sent packet with 1200 bytes of one stream, a received ACK and the
    /// HTTP/3 DATA frame on those bytes. The packets go to [`STREAMS`]
    /// request streams in turn, [`RUN`] packets each, for the Streams and
    /// Packets views (spec §6.5, §6.6).
    Streams,
}

/// The request streams of [`Mix::Streams`]: 0, 4, 8, …
pub const STREAMS: u64 = 100;

/// The packets in a row that [`Mix::Streams`] gives one stream.
pub const RUN: u64 = 100;

/// Writes events until at least `target_bytes` have been written. Returns the
/// number of events.
pub fn write<W: Write>(w: &mut W, format: Format, target_bytes: u64, mix: Mix) -> io::Result<u64> {
    // A draft version of an event schema ends in "-" and the draft's number
    // (quic-events-14 §2.1, h3-events-14 §2.1).
    let schemas = match mix {
        Mix::Congestion => r#"["urn:ietf:params:qlog:events:quic-14"]"#,
        Mix::Streams => {
            r#"["urn:ietf:params:qlog:events:quic-14","urn:ietf:params:qlog:events:http3-14"]"#
        }
    };
    let trace_fields = format!(
        r#""vantage_point":{{"name":"synthetic","type":"client"}},"event_schemas":{schemas},"common_fields":{{"group_id":"synthetic","time_format":"relative_to_epoch","reference_time":{{"clock_type":"system","epoch":"1970-01-01T00:00:00.000Z"}}}}"#
    );
    let mut written = 0u64;
    match format {
        Format::Json => put(
            w,
            &mut written,
            &format!(
                r#"{{"file_schema":"urn:ietf:params:qlog:file:contained","serialization_format":"application/qlog+json","traces":[{{{trace_fields},"events":["#
            ),
        )?,
        Format::JsonSeq => put(
            w,
            &mut written,
            &format!(
                "\x1E{{\"file_schema\":\"urn:ietf:params:qlog:file:sequential\",\"serialization_format\":\"application/qlog+json-seq\",\"trace\":{{{trace_fields}}}}}\n"
            ),
        )?,
    }
    let mut buf = String::new();
    let mut n = 0u64;
    loop {
        // Check before writing so that `written` alone decides when to stop.
        let done = written >= target_bytes;
        if done && n > 0 {
            break;
        }
        buf.clear();
        match format {
            Format::Json if n > 0 => buf.push_str(",\n"),
            Format::Json => {}
            Format::JsonSeq => buf.push('\x1E'),
        }
        event(&mut buf, n, mix);
        if format == Format::JsonSeq {
            buf.push('\n');
        }
        put(w, &mut written, &buf)?;
        n += 1;
    }
    if format == Format::Json {
        put(w, &mut written, "]}]}")?;
    }
    // A buffered writer's Drop discards flush errors; surface them here.
    w.flush()?;
    Ok(n)
}

fn put<W: Write>(w: &mut W, written: &mut u64, s: &str) -> io::Result<()> {
    *written += s.len() as u64;
    w.write_all(s.as_bytes())
}

/// Event `i`: a sent packet, a received ACK, then a metrics update or an
/// HTTP/3 DATA frame, every 10 µs.
fn event(buf: &mut String, i: u64, mix: Mix) {
    let t = i as f64 * 0.01;
    let pn = i / 3;
    // The stream packet `pn` sends on, and its offset there.
    let (stream, chunk) = match mix {
        Mix::Congestion => (0, pn),
        Mix::Streams => {
            let run = pn / RUN;
            (4 * (run % STREAMS), run / STREAMS * RUN + pn % RUN)
        }
    };
    let _ = match (i % 3, mix) {
        (0, _) => write!(
            buf,
            r#"{{"time":{t:.2},"name":"quic:packet_sent","data":{{"header":{{"packet_type":"1RTT","packet_number":{pn}}},"raw":{{"length":1252,"payload_length":1220}},"frames":[{{"frame_type":"stream","stream_id":{stream},"offset":{off},"raw":{{"length":1200}}}}]}}}}"#,
            off = chunk * 1200
        ),
        (1, _) => write!(
            buf,
            r#"{{"time":{t:.2},"name":"quic:packet_received","data":{{"header":{{"packet_type":"1RTT","packet_number":{pn}}},"raw":{{"length":40,"payload_length":8}},"frames":[{{"frame_type":"ack","acked_ranges":[[0,{pn}]]}}]}}}}"#
        ),
        (_, Mix::Congestion) => write!(
            buf,
            r#"{{"time":{t:.2},"name":"quic:recovery_metrics_updated","data":{{"congestion_window":{cw},"bytes_in_flight":{bif},"smoothed_rtt":25.0}}}}"#,
            cw = 12000 + (pn % 100) * 1200,
            bif = (pn % 10) * 1252
        ),
        (_, Mix::Streams) => write!(
            buf,
            r#"{{"time":{t:.2},"name":"http3:frame_created","data":{{"stream_id":{stream},"frame":{{"frame_type":"data","raw":{{"length":1200}}}}}}}}"#
        ),
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load_bytes;
    use crate::trace::TraceEntry;
    use crate::wire::{self, Direction};
    use crate::{packetization, streams};

    fn check(format: Format) {
        let mut out = Vec::new();
        let n = write(&mut out, format, 50_000, Mix::Congestion).unwrap();
        assert!(out.len() >= 50_000);
        let file = load_bytes(out).unwrap();
        assert!(file.warnings.is_empty(), "{:?}", file.warnings);
        let TraceEntry::Trace(t) = &file.traces[0] else {
            panic!()
        };
        assert!(t.warnings.is_empty(), "{:?}", t.warnings);
        // Draft versions of an event schema end in the draft's number
        // (quic-events-14 §2.1).
        assert_eq!(
            t.meta.event_schemas,
            ["urn:ietf:params:qlog:events:quic-14"]
        );
        assert!(!t.truncated);
        assert_eq!(t.events.len() as u64, n);
        assert_eq!(t.events.names.len(), 3);
    }

    #[test]
    fn synthetic_files_load_cleanly() {
        check(Format::Json);
        check(Format::JsonSeq);
    }

    #[test]
    fn a_streams_offsets_continue_into_its_next_run() {
        // Stream 0's second run starts at packet STREAMS * RUN, which is
        // event 3 times that: its offset goes on from the first run's
        // RUN packets, and its HTTP/3 frame two events later is on stream 0.
        let mut buf = String::new();
        event(&mut buf, 3 * STREAMS * RUN, Mix::Streams);
        assert!(
            buf.contains(&format!(r#""stream_id":0,"offset":{}"#, RUN * 1200)),
            "{buf}"
        );
        buf.clear();
        event(&mut buf, 3 * STREAMS * RUN + 2, Mix::Streams);
        assert!(buf.contains("http3:frame_created"), "{buf}");
        assert!(buf.contains(r#""stream_id":0,"#), "{buf}");
    }

    #[test]
    fn a_streams_file_sends_runs_of_100_packets_per_stream_with_http3_data() {
        let mut out = Vec::new();
        let n = write(&mut out, Format::JsonSeq, 300_000, Mix::Streams).unwrap();
        let file = load_bytes(out).unwrap();
        let TraceEntry::Trace(t) = &file.traces[0] else {
            panic!()
        };
        assert!(file.warnings.is_empty() && t.warnings.is_empty());
        assert_eq!(
            t.meta.event_schemas,
            [
                "urn:ietf:params:qlog:events:quic-14",
                "urn:ietf:params:qlog:events:http3-14"
            ]
        );
        assert_eq!(t.events.len() as u64, n);
        // Group 1, "synthetic": group 0 holds events without a group_id.
        assert_eq!(t.groups, ["", "synthetic"]);
        let w = wire::derive(&file, t, 1, Direction::Sent);
        assert!(w.warnings.is_empty(), "{:?}", w.warnings);
        // Every third event is a packet_sent with 1200 bytes of one stream.
        let packets = n.div_ceil(3);
        let m = streams::multiplex(&w, &t.events);
        assert!(!m.by_index && m.warnings.is_empty());
        assert_eq!(m.items.len() as u64, packets);
        assert_eq!(m.total, packets as f64 * 1200.0);
        // Streams 0, 4, 8, … in runs of 100 packets, each run going on
        // from the stream's last byte.
        assert!(m.rows.len() >= 4, "{}", m.rows.len());
        for (k, r) in m.rows.iter().enumerate() {
            assert_eq!(r.stream_id, 4 * k as u64);
            assert_eq!(r.first, k as f64 * 120_000.0);
            assert_eq!(r.bytes, r.frames * 1200);
            assert_eq!(r.retransmitted, 0);
        }
        assert_eq!(m.rows[0].frames, 100);
        let offsets: Vec<u64> = m.items.iter().take(101).map(|i| i.offset).collect();
        assert_eq!(offsets[99..], [99 * 1200, 0]);
        // An HTTP/3 DATA frame on each STREAM frame's bytes, 16 bytes into
        // its packet: 1252 - 1220 - 16 bytes of header.
        let p = packetization::packetize(&w, &t.events);
        assert!(p.has_h3 && p.warnings.is_empty());
        let data: Vec<(f64, u64)> = p
            .frames
            .iter()
            .filter(|b| matches!(b.kind, packetization::FrameKind::Stream(_)))
            .map(|b| (b.x, b.width))
            .collect();
        let h3: Vec<(f64, u64)> = p.h3.iter().map(|b| (b.x, b.width)).collect();
        // The last packet's DATA frame comes two events after it, if at all.
        assert_eq!(h3.len() as u64, n / 3);
        assert!(data.starts_with(&h3));
        assert_eq!(h3[..2], [(16.0, 1200), (1268.0, 1200)]);
        assert!(p.h3.iter().all(|b| b.frame_type == wire::H3FrameType::Data));
    }
}
