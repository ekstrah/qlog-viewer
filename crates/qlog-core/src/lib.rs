//! qlog-core: loading and indexing qlog files written to the current IETF
//! qlog drafts. No GUI dependencies.

pub mod congestion;
pub mod detail;
pub mod file;
pub mod filter;
pub mod head;
pub mod index;
pub mod lod;
pub mod num;
pub mod packetization;
pub mod quic;
mod seq;
pub mod sequence;
pub mod streams;
pub mod synth;
pub mod trace;
mod walker;
pub mod warnings;
pub mod wire;

pub use file::{FileError, Format, LoadedFile, load_bytes, open};
pub use index::EventIndex;
pub use trace::{Trace, TraceEntry, TraceError, TraceMeta};
pub use warnings::{WarningKind, Warnings};

/// The draft revisions this build follows (spec §2). Keep in step with README.md.
pub const TARGETED_DRAFTS: &[(&str, &str)] = &[
    ("draft-ietf-quic-qlog-main-schema", "15"),
    ("draft-ietf-quic-qlog-quic-events", "14"),
    ("draft-ietf-quic-qlog-h3-events", "14"),
    ("draft-huitema-quic-qlog-multipath", "00"),
];

#[cfg(test)]
mod tests {
    use super::TARGETED_DRAFTS;

    #[test]
    fn readme_lists_every_targeted_draft() {
        let readme = include_str!("../../../README.md");
        for (draft, rev) in TARGETED_DRAFTS {
            let name = format!("{draft}-{rev}");
            assert!(readme.contains(&name), "README.md does not list {name}");
        }
    }
}
