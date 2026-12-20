//! Scale test (spec §10.4). Run by hand, in release:
//!
//! cargo test --release -p qlog-core --test scale -- --ignored --nocapture
//!
//! QLOG_SCALE_MB sets the file size (default 1024).
//!
//! cargo test --release -p qlog-core --test scale lod -- --ignored --nocapture
//!
//! times the level-of-detail pyramid on 10M points (spec §4, M2).

use std::fs::File;
use std::io::BufWriter;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

use qlog_core::filter::{EventFilter, filter_rows};
use qlog_core::lod::Series;
use qlog_core::synth::Mix;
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
        qlog_core::synth::write(&mut w, Format::JsonSeq, mb * 1_000_000, Mix::Congestion).unwrap();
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

/// spec §4 (M2): a zoomed-out 10M-point series draws at interactive rates. A
/// frame draws a few series of at most two points per pixel, so the time to
/// pick them must stay far below a 16 ms frame.
#[test]
#[ignore = "large; run by hand before closing a milestone"]
fn lod_10m_points() {
    const N: usize = 10_000_000;
    let mut y = 0.0;
    let pts: Vec<[f64; 2]> = (0..N)
        .map(|i| {
            // A sawtooth with a collapse every 100k points, like a cwnd.
            y = if i % 100_000 == 0 { 1.0 } else { y + 1.0 };
            [i as f64 * 0.001, y]
        })
        .collect();
    let rows = (0..N as u32).collect();
    let start = Instant::now();
    let s = Series::new(pts, rows);
    let build = start.elapsed();
    let mb = s.heap_bytes() as f64 / 1e6;

    let last_x = s.pts[N - 1][0];
    let start = Instant::now();
    let full = s.visible(0.0, last_x, 2 * 2560);
    let zoomed = s.visible(last_x * 0.4, last_x * 0.41, 2 * 2560);
    let pick = start.elapsed();
    println!(
        "{N} points: pyramid built in {build:?} ({mb:.0} MB), two visible() calls in {pick:?} -> {} + {} points",
        full.len(),
        zoomed.len()
    );
    assert!(full.len() <= 2 * 2560 && zoomed.len() <= 2 * 2560);
    assert!(full.iter().any(|p| p[1] == 1.0), "the collapses survive");
    assert!(pick.as_secs_f64() < 0.005, "visible() took {pick:?}");
    assert!(build.as_secs_f64() < 1.0, "the pyramid took {build:?}");
}
