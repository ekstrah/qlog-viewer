//! Writes a synthetic, schema-valid qlog file (spec §10.4).
//!
//! Usage: gen_synthetic <out-path> <size-in-MB> [json|seq] [streams]
//!
//! `streams` writes STREAM frames over 100 streams and the HTTP/3 frames on
//! them, for the Streams and Packets views (`synth::Mix::Streams`).

use std::ffi::OsString;
use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;
use std::process::ExitCode;

use qlog_core::Format;
use qlog_core::synth::Mix;

fn main() -> ExitCode {
    // The path stays an OsString: non-UTF-8 names work (spec §3.5).
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let (Some(path), Some(mb)) = (
        args.first().map(PathBuf::from),
        args.get(1)
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<u64>().ok()),
    ) else {
        eprintln!("usage: gen_synthetic <out-path> <size-in-MB> [json|seq] [streams]");
        return ExitCode::FAILURE;
    };
    let format_arg = args.get(2).map(|s| s.to_string_lossy());
    let format = match format_arg.as_deref() {
        None | Some("seq") => Format::JsonSeq,
        Some("json") => Format::Json,
        Some(other) => {
            eprintln!("unknown format {other:?}: use json or seq");
            return ExitCode::FAILURE;
        }
    };
    let mix_arg = args.get(3).map(|s| s.to_string_lossy());
    let mix = match mix_arg.as_deref() {
        None => Mix::Congestion,
        Some("streams") => Mix::Streams,
        Some(other) => {
            eprintln!("unknown mix {other:?}: use streams");
            return ExitCode::FAILURE;
        }
    };
    let Some(bytes) = mb.checked_mul(1_000_000) else {
        eprintln!(
            "size {mb} MB overflows: use at most {} MB",
            u64::MAX / 1_000_000
        );
        return ExitCode::FAILURE;
    };
    let shown = path.display();
    let result = File::create(&path).and_then(|f| {
        let mut w = BufWriter::new(f);
        qlog_core::synth::write(&mut w, format, bytes, mix)
    });
    match result {
        Ok(n) => {
            println!("wrote {n} events to {shown}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("cannot write {shown}: {e}");
            ExitCode::FAILURE
        }
    }
}
