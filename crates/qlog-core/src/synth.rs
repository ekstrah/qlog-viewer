//! Synthetic, schema-valid qlog of a requested size, for the scale test and
//! manual checks (spec §10.4). Events follow quic-events-14 §5.5, §5.6, §7.2.

use std::fmt::Write as _;
use std::io::{self, Write};

use crate::file::Format;

/// Writes events until at least `target_bytes` have been written. Returns the
/// number of events.
pub fn write<W: Write>(w: &mut W, format: Format, target_bytes: u64) -> io::Result<u64> {
    let trace_fields = r#""vantage_point":{"name":"synthetic","type":"client"},"event_schemas":["urn:ietf:params:qlog:events:quic"],"common_fields":{"group_id":"synthetic","time_format":"relative_to_epoch","reference_time":{"clock_type":"system","epoch":"1970-01-01T00:00:00.000Z"}}"#;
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
        event(&mut buf, n);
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

/// Event `i`: a sent packet, a received ACK, or a metrics update, every 10 µs.
fn event(buf: &mut String, i: u64) {
    let t = i as f64 * 0.01;
    let pn = i / 3;
    let _ = match i % 3 {
        0 => write!(
            buf,
            r#"{{"time":{t:.2},"name":"quic:packet_sent","data":{{"header":{{"packet_type":"1RTT","packet_number":{pn}}},"raw":{{"length":1252,"payload_length":1220}},"frames":[{{"frame_type":"stream","stream_id":0,"offset":{off},"raw":{{"length":1200}}}}]}}}}"#,
            off = pn * 1200
        ),
        1 => write!(
            buf,
            r#"{{"time":{t:.2},"name":"quic:packet_received","data":{{"header":{{"packet_type":"1RTT","packet_number":{pn}}},"raw":{{"length":40,"payload_length":8}},"frames":[{{"frame_type":"ack","acked_ranges":[[0,{pn}]]}}]}}}}"#
        ),
        _ => write!(
            buf,
            r#"{{"time":{t:.2},"name":"quic:recovery_metrics_updated","data":{{"congestion_window":{cw},"bytes_in_flight":{bif},"smoothed_rtt":25.0}}}}"#,
            cw = 12000 + (pn % 100) * 1200,
            bif = (pn % 10) * 1252
        ),
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load_bytes;
    use crate::trace::TraceEntry;

    fn check(format: Format) {
        let mut out = Vec::new();
        let n = write(&mut out, format, 50_000).unwrap();
        assert!(out.len() >= 50_000);
        let file = load_bytes(out).unwrap();
        assert!(file.warnings.is_empty(), "{:?}", file.warnings);
        let TraceEntry::Trace(t) = &file.traces[0] else {
            panic!()
        };
        assert!(t.warnings.is_empty(), "{:?}", t.warnings);
        assert!(!t.truncated);
        assert_eq!(t.events.len() as u64, n);
        assert_eq!(t.events.names.len(), 3);
    }

    #[test]
    fn synthetic_files_load_cleanly() {
        check(Format::Json);
        check(Format::JsonSeq);
    }
}
