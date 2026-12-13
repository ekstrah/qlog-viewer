//! Scale test (spec §10.4). Run by hand, in release:
//!
//! cargo test --release -p qlog-core --test scale -- --ignored --nocapture
//!
//! QLOG_SCALE_MB sets the file size (default 1024).

use std::fs::File;
use std::io::BufWriter;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

use qlog_core::filter::{EventFilter, filter_rows};
use qlog_core::{Format, TraceEntry};

#[test]
#[ignore = "large; run by hand before closing a milestone"]
fn one_gigabyte_loads_within_targets() {
    let mb: u64 = std::env::var("QLOG_SCALE_MB")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1024);
    let path = std::env::temp_dir().join(format!("qlog-scale-{mb}mb.sqlog"));
    if !path.exists() {
        // Write under another name and rename when complete, so an interrupted
        // run never leaves a partial file that later runs would reuse.
        let partial = path.with_extension("partial");
        let mut w = BufWriter::new(File::create(&partial).unwrap());
        qlog_core::synth::write(&mut w, Format::JsonSeq, mb * 1_000_000).unwrap();
        drop(w);
        std::fs::rename(&partial, &path).unwrap();
    }
    let start = Instant::now();
    let file = qlog_core::open(&path, &AtomicU64::new(0)).unwrap();
    let load = start.elapsed();
    let TraceEntry::Trace(t) = &file.traces[0] else {
        panic!("expected a trace")
    };
    let n = t.events.len();
    let per_event = t.events.heap_bytes() as f64 / n as f64;

    let mut f = EventFilter::all(&t.events, Some(1));
    f.names[0] = false;
    let start = Instant::now();
    let rows = filter_rows(&t.events, &f);
    let filter = start.elapsed();

    println!(
        "{mb} MB, {n} events: load {load:?}, index {per_event:.1} B/event, filter {filter:?} -> {} rows",
        rows.len()
    );
    assert!(t.warnings.is_empty(), "{:?}", t.warnings);
    assert!(per_event < 40.0, "index uses {per_event:.1} B/event");
    if mb >= 1024 {
        assert!(load.as_secs_f64() < 10.0, "load took {load:?}");
    }
}
