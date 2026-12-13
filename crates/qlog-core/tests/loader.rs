//! End-to-end loading through the public API (spec §5.1–5.3): format
//! dispatch, event spans, and files opened from disk through the mmap.

use std::sync::atomic::{AtomicU64, Ordering};

use qlog_core::{FileError, Format, LoadedFile, Trace, TraceEntry, load_bytes};

fn trace(f: &LoadedFile) -> &Trace {
    match &f.traces[0] {
        TraceEntry::Trace(t) => t,
        TraceEntry::Error(e) => panic!("unexpected TraceError: {e:?}"),
    }
}

const JSON: &str = r#"{"file_schema": "urn:ietf:params:qlog:file:contained", "serialization_format": "application/qlog+json",
  "traces": [{"event_schemas": ["urn:ietf:params:qlog:events:quic"], "events": [
    {"time": 1, "name": "quic:a", "data": {}},
    {"time": 2, "name": "quic:b", "data": {}}]}]}"#;

const SEQ: &str = "\x1E{\"file_schema\": \"urn:ietf:params:qlog:file:sequential\", \"serialization_format\": \"application/qlog+json-seq\", \"trace\": {\"event_schemas\": [\"urn:ietf:params:qlog:events:quic\"]}}\n\x1E{\"time\": 1, \"name\": \"quic:a\", \"data\": {}}\n";

#[test]
fn both_formats_dispatch_and_spans_point_into_the_file() {
    let f = load_bytes(JSON.as_bytes().to_vec()).unwrap();
    assert_eq!(f.format, Format::Json);
    let t = trace(&f);
    assert_eq!(
        f.event_bytes(t, 1),
        br#"{"time": 2, "name": "quic:b", "data": {}}"#
    );

    let f = load_bytes(SEQ.as_bytes().to_vec()).unwrap();
    assert_eq!(f.format, Format::JsonSeq);
    let t = trace(&f);
    assert_eq!(
        f.event_bytes(t, 0),
        br#"{"time": 1, "name": "quic:a", "data": {}}"#
    );
}

#[test]
fn content_decides_the_format_not_the_extension() {
    assert!(matches!(
        load_bytes(b"[1, 2]".to_vec()),
        Err(FileError::NotQlog)
    ));
    assert!(matches!(load_bytes(Vec::new()), Err(FileError::NotQlog)));
}

#[test]
fn open_reads_through_the_mmap_and_reports_progress() {
    let dir = std::env::temp_dir().join(format!("qlog-core-open-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // A JSON-SEQ file named .qlog: the extension is ignored.
    let path = dir.join("seq-named.qlog");
    std::fs::write(&path, SEQ).unwrap();
    let progress = AtomicU64::new(0);
    let f = qlog_core::open(&path, &progress).unwrap();
    assert_eq!(f.format, Format::JsonSeq);
    assert_eq!(trace(&f).events.len(), 1);
    assert_eq!(progress.load(Ordering::Relaxed), SEQ.len() as u64);

    let empty = dir.join("empty.qlog");
    std::fs::write(&empty, b"").unwrap();
    assert!(matches!(
        qlog_core::open(&empty, &progress),
        Err(FileError::NotQlog)
    ));
    assert!(matches!(
        qlog_core::open(&dir.join("missing.qlog"), &progress),
        Err(FileError::Io(_))
    ));
    std::fs::remove_dir_all(&dir).unwrap();
}
