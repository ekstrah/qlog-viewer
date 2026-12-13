//! The app shell (spec §6.1): files and traces on the left, the event list in
//! the middle, event detail on the right, warnings at the bottom.

use std::path::PathBuf;
use std::time::Duration;

use qlog_core::trace::VantagePointType;
use qlog_core::{LoadedFile, Trace, TraceEntry, Warnings};

use crate::event_list::{self, EventList};
use crate::loader::Loading;

enum FileState {
    Loading(Loading),
    Loaded(LoadedFile),
    Failed(String),
}

struct FileSlot {
    path: PathBuf,
    state: FileState,
    /// Event count per group, per trace entry (empty for a TraceError).
    group_counts: Vec<Vec<u64>>,
}

/// The selected trace and group (spec §3.4); `group` is `None` for all groups
/// of the trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Selection {
    file: usize,
    trace: usize,
    group: Option<u32>,
}

enum Detail {
    None,
    /// Pretty JSON of the event at this index row.
    Event {
        row: u32,
        text: String,
    },
    /// Raw file text starting at a warning's byte offset.
    Raw {
        offset: u64,
        text: String,
    },
}

pub struct App {
    files: Vec<FileSlot>,
    selection: Option<Selection>,
    list: Option<EventList>,
    detail: Detail,
    /// The event row the detail panel last built, so a raw snippet is not
    /// replaced until the selection changes.
    shown_row: Option<u32>,
    show_about: bool,
}

/// How much raw text a warning's offset link shows.
const RAW_SNIPPET: usize = 4096;

impl App {
    pub fn new(ctx: &egui::Context, paths: Vec<PathBuf>) -> Self {
        let mut app = App {
            files: Vec::new(),
            selection: None,
            list: None,
            detail: Detail::None,
            shown_row: None,
            show_about: false,
        };
        for p in paths {
            app.open(ctx, p);
        }
        app
    }

    fn open(&mut self, ctx: &egui::Context, path: PathBuf) {
        let ctx = ctx.clone();
        let loading = Loading::spawn(path.clone(), move || ctx.request_repaint());
        self.files.push(FileSlot {
            path,
            state: FileState::Loading(loading),
            group_counts: Vec::new(),
        });
    }

    fn poll_loaders(&mut self, ctx: &egui::Context) {
        let mut busy = false;
        for slot in &mut self.files {
            let FileState::Loading(l) = &slot.state else {
                continue;
            };
            match l.poll() {
                None => busy = true,
                Some(Ok(file)) => {
                    slot.group_counts = file
                        .traces
                        .iter()
                        .map(|t| match t {
                            TraceEntry::Trace(t) => {
                                qlog_core::filter::group_counts(&t.events, t.groups.len())
                            }
                            TraceEntry::Error(_) => Vec::new(),
                        })
                        .collect();
                    slot.state = FileState::Loaded(file);
                }
                Some(Err(e)) => slot.state = FileState::Failed(e),
            }
        }
        if busy {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn select(&mut self, sel: Selection) {
        if self.selection == Some(sel) {
            return;
        }
        self.selection = Some(sel);
        self.detail = Detail::None;
        self.shown_row = None;
        self.list = self
            .selected_trace()
            .map(|(_, t)| EventList::new(t, sel.group));
    }

    fn selected_trace(&self) -> Option<(&LoadedFile, &Trace)> {
        let sel = self.selection?;
        let FileState::Loaded(file) = &self.files.get(sel.file)?.state else {
            return None;
        };
        match file.traces.get(sel.trace)? {
            TraceEntry::Trace(t) => Some((file, t)),
            TraceEntry::Error(_) => None,
        }
    }

    fn menu_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button("Open…").clicked()
                && let Some(paths) = rfd::FileDialog::new()
                    .set_title("Open qlog files")
                    .pick_files()
            {
                for p in paths {
                    self.open(ui.ctx(), p);
                }
            }
            if ui.button("About").clicked() {
                self.show_about = true;
            }
        });
    }

    fn files_ui(&mut self, ui: &mut egui::Ui) {
        let mut clicked = None;
        let mut close = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            if self.files.is_empty() {
                ui.label("Open or drop .qlog / .sqlog files.");
            }
            for (fi, slot) in self.files.iter().enumerate() {
                ui.horizontal(|ui| {
                    if ui.small_button("×").on_hover_text("Close").clicked() {
                        close = Some(fi);
                    }
                    ui.strong(file_label(slot))
                        .on_hover_text(slot.path.display().to_string());
                    if let FileState::Loaded(file) = &slot.state {
                        if file.truncated {
                            ui.colored_label(ui.visuals().error_fg_color, "truncated");
                        }
                        let n = file.warnings.total();
                        if n > 0 {
                            let badge = format!("{n} file warnings");
                            ui.colored_label(ui.visuals().warn_fg_color, badge);
                        }
                    }
                });
                ui.indent(fi, |ui| match &slot.state {
                    FileState::Loading(l) => {
                        ui.add(egui::ProgressBar::new(l.fraction()).show_percentage());
                    }
                    FileState::Failed(e) => {
                        ui.colored_label(ui.visuals().error_fg_color, e);
                    }
                    FileState::Loaded(file) => {
                        if file.traces.is_empty() {
                            ui.label("no traces");
                        }
                        for (ti, entry) in file.traces.iter().enumerate() {
                            match entry {
                                TraceEntry::Error(e) => {
                                    ui.colored_label(
                                        ui.visuals().error_fg_color,
                                        format!("TraceError: {}", e.error_description),
                                    );
                                }
                                TraceEntry::Trace(t) => {
                                    let counts = &slot.group_counts[ti];
                                    if let Some(sel) = self.trace_ui(ui, fi, ti, t, counts) {
                                        clicked = Some(sel);
                                    }
                                }
                            }
                        }
                    }
                });
            }
        });
        if let Some(fi) = close {
            self.files.remove(fi);
            self.selection = None;
            self.list = None;
            self.detail = Detail::None;
            self.shown_row = None;
        } else if let Some(sel) = clicked {
            self.select(sel);
        }
    }

    /// One trace row, with its groups as children when it has more than one.
    fn trace_ui(
        &self,
        ui: &mut egui::Ui,
        file: usize,
        trace: usize,
        t: &Trace,
        counts: &[u64],
    ) -> Option<Selection> {
        let mut clicked = None;
        let groups: Vec<u32> = (0..counts.len() as u32)
            .filter(|&g| counts[g as usize] > 0)
            .collect();
        let title = t
            .meta
            .title
            .clone()
            .unwrap_or_else(|| format!("trace {}", trace + 1));
        let vp = match t.meta.vantage_point.as_ref().map(|v| v.kind) {
            Some(VantagePointType::Client) => "client",
            Some(VantagePointType::Server) => "server",
            Some(VantagePointType::Network) => "network",
            Some(VantagePointType::Unknown) => "unknown",
            Some(VantagePointType::Unrecognized) => "?",
            None => "no vantage point",
        };
        let selected = self
            .selection
            .is_some_and(|s| s.file == file && s.trace == trace);
        ui.horizontal_wrapped(|ui| {
            let text = format!("{title} · {vp} · {} events", t.events.len());
            if ui.selectable_label(selected, text).clicked() {
                clicked = Some(Selection {
                    file,
                    trace,
                    group: trace_default_group(counts),
                });
            }
            if t.truncated {
                ui.colored_label(ui.visuals().error_fg_color, "truncated");
            }
            let n = t.warnings.total();
            if n > 0 {
                ui.colored_label(ui.visuals().warn_fg_color, format!("{n} warnings"));
            }
        });
        if groups.len() > 1 {
            ui.indent((file, trace), |ui| {
                let all = Selection {
                    file,
                    trace,
                    group: None,
                };
                let label = format!("All groups ({})", t.events.len());
                if ui
                    .selectable_label(self.selection == Some(all), label)
                    .clicked()
                {
                    clicked = Some(all);
                }
                for g in groups {
                    let name = event_list::group_name(t, g);
                    let sel = Selection {
                        file,
                        trace,
                        group: Some(g),
                    };
                    let label = format!("{name} ({})", counts[g as usize]);
                    if ui
                        .selectable_label(self.selection == Some(sel), label)
                        .clicked()
                    {
                        clicked = Some(sel);
                    }
                }
            });
        }
        clicked
    }

    /// File-level warnings of every open file (a file can have them with no
    /// trace to select), then the selected trace's own warnings.
    fn warnings_ui(&mut self, ui: &mut egui::Ui) {
        let mut open_at = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.strong("Warnings");
            let mut any = false;
            for (fi, slot) in self.files.iter().enumerate() {
                let FileState::Loaded(file) = &slot.state else {
                    continue;
                };
                let name = file_label(slot);
                if file.truncated {
                    any = true;
                    let note = format!("{name}: the file ends before its JSON is complete.");
                    ui.colored_label(ui.visuals().error_fg_color, note);
                }
                any |= !file.warnings.is_empty();
                if let Some(off) = warning_rows(ui, &name, &file.warnings) {
                    open_at = Some((fi, off));
                }
            }
            if let Some(sel) = self.selection
                && let FileState::Loaded(file) = &self.files[sel.file].state
                && let TraceEntry::Trace(t) = &file.traces[sel.trace]
            {
                if t.truncated {
                    any = true;
                    let note = if t.meta.common_fields.is_some() {
                        "Trace is truncated: the file ends before the trace is complete."
                    } else {
                        "Trace is truncated, and common_fields was never seen: draft defaults were used."
                    };
                    ui.colored_label(ui.visuals().error_fg_color, note);
                }
                any |= !t.warnings.is_empty();
                if let Some(off) = warning_rows(ui, "trace", &t.warnings) {
                    open_at = Some((sel.file, off));
                }
            }
            if !any {
                ui.label("None.");
            }
        });
        if let Some((fi, offset)) = open_at
            && let FileState::Loaded(file) = &self.files[fi].state
        {
            let bytes = file.bytes();
            let start = (offset as usize).min(bytes.len());
            let end = (start + RAW_SNIPPET).min(bytes.len());
            let text = String::from_utf8_lossy(&bytes[start..end]).into_owned();
            self.detail = Detail::Raw { offset, text };
        }
    }

    fn detail_ui(&mut self, ui: &mut egui::Ui) {
        let selected = self.list.as_ref().and_then(|l| l.selected);
        if let Some(row) = row_to_show(selected, self.shown_row)
            && let Some((file, t)) = self.selected_trace()
        {
            let text = qlog_core::detail::pretty(file.event_bytes(t, row as usize));
            self.detail = Detail::Event { row, text };
        }
        self.shown_row = selected;
        let (title, text) = match &self.detail {
            Detail::None => {
                ui.label("Select an event to see its JSON.");
                return;
            }
            Detail::Event { row, text } => (format!("Event (row {row})"), text.as_str()),
            Detail::Raw { offset, text } => (format!("Raw text at byte {offset}"), text.as_str()),
        };
        let mut show = false;
        ui.horizontal(|ui| {
            ui.strong(title);
            if ui.small_button("Copy").clicked() {
                ui.ctx().copy_text(text.to_owned());
            }
            if matches!(self.detail, Detail::Event { .. })
                && ui.small_button("Show in event list").clicked()
            {
                show = true;
            }
        });
        egui::ScrollArea::both().show(ui, |ui| {
            let mut ro = text;
            ui.add(
                egui::TextEdit::multiline(&mut ro)
                    .code_editor()
                    .desired_width(f32::INFINITY),
            );
        });
        if show
            && let Some(list) = &mut self.list
            && !list.show_selected()
        {
            list.selected = None;
        }
    }

    fn about_ui(&mut self, ctx: &egui::Context) {
        egui::Window::new("About qlog-viewer")
            .open(&mut self.show_about)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.label("Reads qlog written to these drafts (main-schema-15 §13):");
                for (draft, rev) in qlog_core::TARGETED_DRAFTS {
                    ui.monospace(format!("{draft}-{rev}"));
                }
                ui.separator();
                ui.label("Serializations: JSON (.qlog, urn:ietf:params:qlog:file:contained)");
                ui.label("and JSON-SEQ (.sqlog, urn:ietf:params:qlog:file:sequential).");
                ui.label("Detected from content, not from the file extension.");
                ui.label("Older qlog versions (0.3/0.4) are not supported.");
            });
    }
}

/// What clicking a trace row selects: all groups when it has more than one
/// group with events, otherwise its only group (spec §3.4).
fn trace_default_group(counts: &[u64]) -> Option<u32> {
    let mut used = counts
        .iter()
        .enumerate()
        .filter(|&(_, &n)| n > 0)
        .map(|(g, _)| g as u32);
    match (used.next(), used.next()) {
        (Some(_), Some(_)) => None,
        (Some(g), None) => Some(g),
        _ => Some(0),
    }
}

/// The row whose JSON the detail panel must build now: the selected row, but
/// only when it differs from the row the panel last showed. A raw snippet
/// opened from a warning therefore stays until the user selects another row.
fn row_to_show(selected: Option<u32>, shown: Option<u32>) -> Option<u32> {
    selected.filter(|_| selected != shown)
}

/// A file's name for labels; non-UTF-8 names are shown lossily (spec §3.5).
fn file_label(slot: &FileSlot) -> String {
    let name = slot.path.file_name().unwrap_or(slot.path.as_os_str());
    name.to_string_lossy().into_owned()
}

/// One line per warning kind, with links to its first byte offsets. Returns a
/// clicked offset.
fn warning_rows(ui: &mut egui::Ui, scope: &str, w: &Warnings) -> Option<u64> {
    let mut clicked = None;
    for (kind, entry) in w.iter() {
        ui.horizontal_wrapped(|ui| {
            ui.label(format!(
                "[{scope}] {}× {} ({})",
                entry.count,
                kind.message(),
                kind.rule()
            ));
            for &off in &entry.offsets {
                if ui.link(format!("@{off}")).clicked() {
                    clicked = Some(off);
                }
            }
        });
    }
    clicked
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_loaders(&ctx);
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        for p in dropped {
            self.open(&ctx, p);
        }

        egui::Panel::top("menu").show(ui, |ui| self.menu_ui(ui));
        egui::Panel::left("files")
            .resizable(true)
            .default_size(280.0)
            .show(ui, |ui| self.files_ui(ui));
        egui::Panel::bottom("warnings")
            .resizable(true)
            .default_size(140.0)
            .show(ui, |ui| self.warnings_ui(ui));
        egui::Panel::right("detail")
            .resizable(true)
            .default_size(380.0)
            .show(ui, |ui| self.detail_ui(ui));
        egui::CentralPanel::default().show(ui, |ui| {
            let Some(sel) = self.selection else {
                ui.label("Select a trace on the left.");
                return;
            };
            let FileState::Loaded(file) = &self.files[sel.file].state else {
                return;
            };
            let TraceEntry::Trace(t) = &file.traces[sel.trace] else {
                return;
            };
            if let Some(list) = &mut self.list {
                list.ui(ui, file, t);
            }
        });
        self.about_ui(&ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_rebuilds_only_on_a_new_selection() {
        assert_eq!(row_to_show(Some(3), None), Some(3));
        assert_eq!(row_to_show(Some(4), Some(3)), Some(4));
        // Same row as last shown: keep whatever the panel shows (it may be a raw snippet).
        assert_eq!(row_to_show(Some(3), Some(3)), None);
        assert_eq!(row_to_show(None, Some(3)), None);
        assert_eq!(row_to_show(None, None), None);
    }

    #[test]
    fn a_trace_row_selects_all_groups_only_when_several_have_events() {
        assert_eq!(trace_default_group(&[0, 4, 1]), None);
        assert_eq!(trace_default_group(&[0, 4, 0]), Some(1));
        assert_eq!(trace_default_group(&[3]), Some(0));
        assert_eq!(trace_default_group(&[0, 0]), Some(0));
        assert_eq!(trace_default_group(&[]), Some(0));
    }
}
