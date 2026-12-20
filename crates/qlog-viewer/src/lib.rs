//! qlog-viewer: a desktop viewer for qlog files written to the current IETF
//! qlog drafts. The binary (main.rs) only parses arguments and starts the app.

pub mod app;
pub mod bytes_view;
pub mod congestion_view;
pub mod event_list;
pub mod export;
pub mod loader;
pub mod packets_view;
pub mod sequence_view;
pub mod streams_view;
