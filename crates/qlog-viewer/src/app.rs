//! The app shell (spec §6.1): files and traces on the left, the selected
//! view (Events or Congestion) in the middle, event detail on the right,
//! warnings at the bottom.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use qlog_core::congestion::{self, CongestionData};
use qlog_core::trace::VantagePointType;
use qlog_core::{LoadedFile, Trace, TraceEntry, Warnings};

use crate::event_list::{self, EventList};
use crate::loader::{Job, Loading};
use crate::{congestion_view, export};

enum FileState {
    Loading(Loading),
    /// Shared with background derivations (spec §5.8).
    Loaded(Arc<LoadedFile>),
    Failed(String),
}

/// A view's derived data (spec §5.8): being derived, ready, or failed.
enum Derived<T> {
    Running(Job<T>),
    Ready(Arc<T>),
    Failed(String),
}

/// An export the user asked for, done at the end of a frame that shows the
/// view (spec §8).
enum Export {
    /// `wait`: first let one frame pass, so the dialog is gone from the screen.
    Png {
        path: PathBuf,
        wait: bool,
    },
    Svg(PathBuf),
}

/// A screenshot on its way for a PNG export.
struct Shot {
    rx: Receiver<Arc<egui::ColorImage>>,
    path: PathBuf,
    /// The view's rect and the scale when the screenshot was asked for.
    rect: egui::Rect,
    pixels_per_point: f32,
}

/// The views in the middle panel (spec §6.1). Later milestones add more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Events,
    Congestion,
}

struct FileSlot {
    path: PathBuf,
    /// The path that identifies this file: canonical when the file exists.
    key: PathBuf,
    state: FileState,
    /// Event count per group, per trace entry (empty for a TraceError).
    group_counts: Vec<Vec<u64>>,
    /// The groups that have events, per trace entry (see [`used_groups`]).
    used_groups: Vec<Vec<u32>>,
    /// Congestion view data per (trace entry, group), derived when first shown.
    congestion: HashMap<(usize, u32), Derived<CongestionData>>,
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
    tab: Tab,
    /// Where the congestion view was drawn this frame, if it was.
    view_rect: Option<egui::Rect>,
    export: Option<Export>,
    shot: Option<Shot>,
    /// The last export's outcome, shown beside the tabs.
    status: Option<String>,
}

/// Height of the scrolling group list under a trace row.
const GROUP_LIST_HEIGHT: f32 = 240.0;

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
            tab: Tab::Events,
            view_rect: None,
            export: None,
            shot: None,
            status: None,
        };
        for p in paths {
            app.open(ctx, p);
        }
        app
    }

    /// Opens a file. A file that is already open is selected instead, unless
    /// its load failed: then it is loaded again in the same slot. The slot is
    /// found by key or by path, because a missing file's key is the path as
    /// given and its key after it exists is canonical.
    fn open(&mut self, ctx: &egui::Context, path: PathBuf) {
        let key = file_key(&path);
        let found = self
            .files
            .iter()
            .position(|f| f.key == key || f.path == path);
        let spawn = |path: &Path| {
            let ctx = ctx.clone();
            Loading::spawn(path.to_path_buf(), move || ctx.request_repaint())
        };
        match found {
            Some(i) if matches!(self.files[i].state, FileState::Failed(_)) => {
                let slot = &mut self.files[i];
                slot.state = FileState::Loading(spawn(&path));
                slot.path = path;
                slot.key = key;
                slot.group_counts.clear();
                slot.used_groups.clear();
                slot.congestion.clear();
            }
            Some(i) => self.focus(i),
            None => self.files.push(FileSlot {
                state: FileState::Loading(spawn(&path)),
                path,
                key,
                group_counts: Vec::new(),
                used_groups: Vec::new(),
                congestion: HashMap::new(),
            }),
        }
    }

    /// Selects the first trace of an already open file (see [`App::open`]). A
    /// file that is still loading, failed, or has no trace stays as it is in
    /// the file list.
    fn focus(&mut self, file: usize) {
        let Some(slot) = self.files.get(file) else {
            return;
        };
        let FileState::Loaded(f) = &slot.state else {
            return;
        };
        let Some(trace) = f
            .traces
            .iter()
            .position(|t| matches!(t, TraceEntry::Trace(_)))
        else {
            return;
        };
        let group = trace_default_group(slot.group_counts.get(trace).map_or(&[], Vec::as_slice));
        self.select(Selection { file, trace, group });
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
                    slot.used_groups = slot.group_counts.iter().map(|c| used_groups(c)).collect();
                    slot.state = FileState::Loaded(Arc::new(file));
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

    /// The congestion data of the selected (trace, group), started in the
    /// background the first time it is asked for. `None` when no single group
    /// is selected: the view needs one connection (spec §3.4).
    fn congestion(&mut self, ctx: &egui::Context) -> Option<&Derived<CongestionData>> {
        let sel = self.selection?;
        let group = sel.group?;
        let slot = self.files.get_mut(sel.file)?;
        let FileState::Loaded(file) = &slot.state else {
            return None;
        };
        let entry = match slot.congestion.entry((sel.trace, group)) {
            Entry::Vacant(v) => {
                let file = Arc::clone(file);
                let wake = ctx.clone();
                let job = Job::spawn(
                    move || match file.traces.get(sel.trace) {
                        Some(TraceEntry::Trace(t)) => Ok(congestion::derive(&file, t, group)),
                        _ => Err("not a trace".to_owned()),
                    },
                    "internal error while deriving the congestion view",
                    move || wake.request_repaint(),
                );
                // Not polled in this call: the worker's repaint, which comes
                // after its result is sent, makes the next frame see it.
                return Some(&*v.insert(Derived::Running(job)));
            }
            Entry::Occupied(o) => o.into_mut(),
        };
        if let Derived::Running(job) = entry
            && let Some(result) = job.poll()
        {
            *entry = match result {
                Ok(d) => Derived::Ready(Arc::new(d)),
                Err(e) => Derived::Failed(e),
            };
            // The warnings panel is drawn before the central panel, so it
            // already showed this frame without the new warnings.
            ctx.request_repaint();
        }
        Some(entry)
    }

    fn congestion_ui(&mut self, ui: &mut egui::Ui) {
        let data = match self.congestion(ui.ctx()) {
            None => {
                ui.label(
                    "The congestion view shows one connection: select one group under the trace.",
                );
                return;
            }
            Some(Derived::Running(_)) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Deriving the congestion view…");
                });
                return;
            }
            Some(Derived::Failed(e)) => {
                ui.colored_label(ui.visuals().error_fg_color, e.as_str());
                return;
            }
            Some(Derived::Ready(d)) => Arc::clone(d),
        };
        if data.is_empty() {
            ui.label("This group has no packet_sent, recovery_metrics_updated or congestion_state_updated events.");
            return;
        }
        let (rect, clicked) = congestion_view::show(ui, &data);
        self.view_rect = Some(rect);
        if let Some(row) = clicked
            && let Some(list) = &mut self.list
        {
            list.selected = Some(row);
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
            // egui's light theme suits figures for paper (spec §8).
            egui::widgets::global_theme_preference_buttons(ui);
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
                                    let used = &slot.used_groups[ti];
                                    if let Some(sel) = self.trace_ui(ui, fi, ti, t, counts, used) {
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
        used: &[u32],
    ) -> Option<Selection> {
        let mut clicked = None;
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
        if used.len() > 1 {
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
                // A trace can have thousands of groups (main-schema-15 §7.3):
                // only the rows in view are formatted and drawn.
                let row_height = ui.spacing().interact_size.y.max(
                    ui.text_style_height(&egui::TextStyle::Body)
                        + 2.0 * ui.spacing().button_padding.y,
                );
                egui::ScrollArea::vertical()
                    .id_salt(("groups", file, trace))
                    .max_height(GROUP_LIST_HEIGHT)
                    .show_rows(ui, row_height, used.len(), |ui, range| {
                        for &g in &used[range] {
                            let name = event_list::group_name(t, g);
                            let sel = Selection {
                                file,
                                trace,
                                group: Some(g),
                            };
                            let label = format!("{name} ({})", counts[g as usize]);
                            // One line per row, as show_rows assumes; the hover
                            // text shows a long group_id in full.
                            let row = egui::Button::selectable(self.selection == Some(sel), label)
                                .truncate();
                            if ui.add(row).on_hover_text(name).clicked() {
                                clicked = Some(sel);
                            }
                        }
                    });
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
                    let note = format!("{name}: reading stopped before the JSON was complete.");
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
                        "Trace is truncated: reading stopped before the trace was complete."
                    } else {
                        "Trace is truncated, and common_fields was never seen: draft defaults were used."
                    };
                    ui.colored_label(ui.visuals().error_fg_color, note);
                }
                any |= !t.warnings.is_empty();
                if let Some(off) = warning_rows(ui, "trace", &t.warnings) {
                    open_at = Some((sel.file, off));
                }
                // Warnings the congestion view found while deriving (spec §9.2).
                if let Some(g) = sel.group
                    && let Some(Derived::Ready(d)) =
                        self.files[sel.file].congestion.get(&(sel.trace, g))
                {
                    any |= !d.warnings.is_empty();
                    if let Some(off) = warning_rows(ui, "congestion", &d.warnings) {
                        open_at = Some((sel.file, off));
                    }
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
        if show && let Some(list) = &mut self.list {
            self.tab = Tab::Events;
            if !list.show_selected() {
                list.selected = None;
            }
        }
    }

    /// The tabs, the export buttons and the selected view.
    fn central_ui(&mut self, ui: &mut egui::Ui) {
        let Some(sel) = self.selection else {
            ui.label("Select a trace on the left.");
            return;
        };
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Events, "Events");
            ui.selectable_value(&mut self.tab, Tab::Congestion, "Congestion");
            if self.tab == Tab::Congestion {
                ui.separator();
                if ui.button("Export PNG…").clicked()
                    && let Some(path) = save_dialog("PNG image", "png")
                {
                    self.export = Some(Export::Png { path, wait: true });
                }
                if ui.button("Export SVG…").clicked()
                    && let Some(path) = save_dialog("SVG image", "svg")
                {
                    self.export = Some(Export::Svg(path));
                }
            }
            if let Some(status) = &self.status {
                ui.label(status.as_str());
            }
        });
        ui.separator();
        if self.tab == Tab::Congestion {
            self.congestion_ui(ui);
            return;
        }
        let FileState::Loaded(file) = &self.files[sel.file].state else {
            return;
        };
        let TraceEntry::Trace(t) = &file.traces[sel.trace] else {
            return;
        };
        if let Some(list) = &mut self.list {
            list.ui(ui, file, t);
        }
    }

    /// Runs at the end of each frame (spec §8). SVG reads the view's layer
    /// back now, after the view has painted and before egui clears it. PNG
    /// lets one frame pass, then asks for a screenshot, and crops it when it
    /// arrives. An export is cancelled, with a status, if the view is not on
    /// screen.
    fn finish_export(&mut self, ctx: &egui::Context) {
        if let Some(shot) = &self.shot
            && let Ok(image) = shot.rx.try_recv()
        {
            self.status = Some(
                match export::write_png(&shot.path, &image, shot.rect, shot.pixels_per_point) {
                    Ok(()) => format!("Saved {}", shot.path.display()),
                    Err(e) => format!("PNG export failed: {e}"),
                },
            );
            self.shot = None;
        }
        let Some(rect) = self.view_rect else {
            if self.export.take().is_some() {
                self.status = Some("Nothing exported: the congestion view is not shown.".into());
            }
            return;
        };
        match self.export.take() {
            None => {}
            Some(Export::Svg(path)) => {
                let shapes = ctx.graphics(|g| {
                    g.get(congestion_view::layer())
                        .map(|l| l.all_entries().cloned().collect::<Vec<_>>())
                        .unwrap_or_default()
                });
                self.status = Some(match std::fs::write(&path, export::svg(&shapes, rect)) {
                    Ok(()) => format!("Saved {}", path.display()),
                    Err(e) => format!("SVG export failed: {e}"),
                });
            }
            Some(Export::Png { path, wait: true }) => {
                self.export = Some(Export::Png { path, wait: false });
                ctx.request_repaint();
            }
            Some(Export::Png { path, wait: false }) => {
                let (tx, rx) = channel();
                let repaint = ctx.clone();
                ctx.request_screenshot(move |image| {
                    // The receiver is gone only if the app closed meanwhile.
                    let _ = tx.send(image);
                    repaint.request_repaint();
                });
                self.shot = Some(Shot {
                    rx,
                    path,
                    rect,
                    pixels_per_point: ctx.pixels_per_point(),
                });
            }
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

/// A save dialog for one file type (spec §8).
fn save_dialog(kind: &str, ext: &str) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title(format!("Export {kind}"))
        .add_filter(kind, &[ext])
        .set_file_name(format!("congestion.{ext}"))
        .save_file()
}

/// The path that identifies a file, so the same file opened by two paths is
/// seen as one: canonical when it exists, else the path as given.
fn file_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The group ids that have events (`counts[g] > 0`), ascending (spec §3.4).
fn used_groups(counts: &[u64]) -> Vec<u32> {
    (0..counts.len() as u32)
        .filter(|&g| counts[g as usize] > 0)
        .collect()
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
        self.view_rect = None;
        egui::CentralPanel::default().show(ui, |ui| self.central_ui(ui));
        self.about_ui(&ctx);
        self.finish_export(&ctx);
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

    #[test]
    fn used_groups_lists_groups_with_events() {
        assert_eq!(used_groups(&[0, 4, 1]), vec![1, 2]);
        assert_eq!(used_groups(&[3]), vec![0]);
        assert_eq!(used_groups(&[]), Vec::<u32>::new());
    }

    #[test]
    fn same_file_opens_once() {
        let dir = std::env::temp_dir().join(format!(
            "qlog-viewer-{}-same_file_opens_once",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.qlog");
        std::fs::write(
            &path,
            r#"{"file_schema":"urn:ietf:params:qlog:file:contained","serialization_format":"application/qlog+json","traces":[{"events":[{"time":1,"name":"quic:a","data":{}}]}]}"#,
        )
        .unwrap();
        let ctx = egui::Context::default();
        let mut app = App::new(&ctx, Vec::new());
        app.open(&ctx, path.clone());
        app.open(&ctx, dir.join(".").join("a.qlog"));
        assert_eq!(app.files.len(), 1);
        let start = std::time::Instant::now();
        while !matches!(app.files[0].state, FileState::Loaded(_)) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "loader timed out"
            );
            app.poll_loaders(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        app.open(&ctx, path);
        assert_eq!(app.files.len(), 1);
        assert_eq!(
            app.selection,
            Some(Selection {
                file: 0,
                trace: 0,
                group: Some(0)
            })
        );
        drop(app); // release the file mapping before deleting the file
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_file_is_retried_when_opened_again() {
        let dir = std::env::temp_dir().join(format!(
            "qlog-viewer-{}-a_failed_file_is_retried_when_opened_again",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("late.qlog");
        let ctx = egui::Context::default();
        let mut app = App::new(&ctx, Vec::new());
        let wait = |app: &mut App, done: fn(&FileState) -> bool| {
            let start = std::time::Instant::now();
            while !done(&app.files[0].state) {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "loader timed out"
                );
                app.poll_loaders(&ctx);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        app.open(&ctx, path.clone());
        wait(&mut app, |s| matches!(s, FileState::Failed(_)));
        std::fs::write(
            &path,
            r#"{"file_schema":"urn:ietf:params:qlog:file:contained","serialization_format":"application/qlog+json","traces":[{"events":[{"time":1,"name":"quic:a","data":{}}]}]}"#,
        )
        .unwrap();
        app.open(&ctx, path);
        assert_eq!(app.files.len(), 1);
        wait(&mut app, |s| matches!(s, FileState::Loaded(_)));
        let FileState::Loaded(file) = &app.files[0].state else {
            unreachable!()
        };
        assert_eq!(file.traces.len(), 1);
        drop(app); // release the file mapping before deleting the file
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finishing_the_congestion_job_requests_a_repaint() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/edge/congestion.qlog");
        // The loader gets its own context, so its late wake-up cannot be
        // taken for the job's.
        let load_ctx = egui::Context::default();
        let ctx = egui::Context::default();
        let mut app = App::new(&load_ctx, vec![path]);
        let start = std::time::Instant::now();
        let timed_out = || assert!(start.elapsed() < Duration::from_secs(10), "timed out");
        // Frames consume the requests made so far (the first ones ask for
        // more themselves, to settle layout).
        let settle = || {
            for _ in 0..5 {
                ctx.run_ui(Default::default(), |_| {})
                    .textures_delta
                    .clear();
            }
            assert!(!ctx.has_requested_repaint());
        };
        while !matches!(app.files[0].state, FileState::Loaded(_)) {
            timed_out();
            app.poll_loaders(&load_ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        settle();
        app.focus(0);
        assert!(matches!(app.congestion(&ctx), Some(Derived::Running(_))));
        // Only the job's own wake-up can raise a request now. It comes after
        // the result is sent, so the result is ready when it appears.
        while !ctx.has_requested_repaint() {
            timed_out();
            std::thread::sleep(Duration::from_millis(5));
        }
        settle();
        assert!(matches!(app.congestion(&ctx), Some(Derived::Ready(_))));
        assert!(ctx.has_requested_repaint());
    }

    #[test]
    fn congestion_data_is_derived_in_the_background_and_cached() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/edge/congestion.qlog");
        let ctx = egui::Context::default();
        let mut app = App::new(&ctx, vec![path]);
        let start = std::time::Instant::now();
        let ready = loop {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out");
            app.poll_loaders(&ctx);
            if matches!(app.files[0].state, FileState::Loaded(_)) && app.selection.is_none() {
                app.focus(0);
            }
            match app.congestion(&ctx) {
                Some(Derived::Ready(d)) => break Arc::clone(d),
                Some(Derived::Failed(e)) => panic!("{e}"),
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        assert_eq!(ready.sent.len(), 5);
        // Asking again returns the cached data, not a new derivation.
        let Some(Derived::Ready(again)) = app.congestion(&ctx) else {
            panic!("not cached")
        };
        assert!(Arc::ptr_eq(&ready, again));
        // All groups: no single connection, so no data.
        app.select(Selection {
            file: 0,
            trace: 0,
            group: None,
        });
        assert!(app.congestion(&ctx).is_none());
    }

    #[test]
    fn svg_export_writes_the_view_at_the_end_of_a_frame() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/edge/congestion.qlog");
        let out =
            std::env::temp_dir().join(format!("qlog-viewer-{}-svg_export.svg", std::process::id()));
        let ctx = egui::Context::default();
        let mut app = App::new(&ctx, vec![fixture]);
        let start = std::time::Instant::now();
        while !matches!(app.congestion(&ctx), Some(Derived::Ready(_))) {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out");
            app.poll_loaders(&ctx);
            if matches!(app.files[0].state, FileState::Loaded(_)) && app.selection.is_none() {
                app.focus(0);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        app.tab = Tab::Congestion;
        app.export = Some(Export::Svg(out.clone()));
        let frame = |app: &mut App| {
            let mut full = ctx.run_ui(Default::default(), |ui| {
                app.view_rect = None;
                egui::CentralPanel::default().show(ui, |ui| app.central_ui(ui));
                app.finish_export(ui.ctx());
            });
            full.textures_delta.clear();
        };
        frame(&mut app);
        frame(&mut app);
        assert!(app.export.is_none());
        let svg = std::fs::read_to_string(&out).unwrap();
        std::fs::remove_file(&out).unwrap();
        assert!(svg.starts_with("<svg") && svg.contains(">time (ms)</tspan>"));
        assert!(
            app.status
                .as_deref()
                .is_some_and(|s| s.starts_with("Saved "))
        );
    }

    #[test]
    fn missing_files_are_keyed_by_their_path() {
        let p = Path::new("/no/such/dir/x.qlog");
        assert_eq!(file_key(p), PathBuf::from("/no/such/dir/x.qlog"));
    }

    #[test]
    fn an_export_is_cancelled_when_the_congestion_view_is_not_shown() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/edge/congestion.qlog");
        let out = std::env::temp_dir().join(format!(
            "qlog-viewer-{}-export_cancelled.svg",
            std::process::id()
        ));
        let ctx = egui::Context::default();
        let mut app = App::new(&ctx, vec![fixture]);
        let start = std::time::Instant::now();
        while !matches!(app.congestion(&ctx), Some(Derived::Ready(_))) {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out");
            app.poll_loaders(&ctx);
            if matches!(app.files[0].state, FileState::Loaded(_)) && app.selection.is_none() {
                app.focus(0);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        app.tab = Tab::Congestion;
        app.select(Selection {
            file: 0,
            trace: 0,
            group: None,
        });
        app.export = Some(Export::Svg(out.clone()));
        let frame = |app: &mut App| {
            let mut full = ctx.run_ui(Default::default(), |ui| {
                app.view_rect = None;
                egui::CentralPanel::default().show(ui, |ui| app.central_ui(ui));
                app.finish_export(ui.ctx());
            });
            full.textures_delta.clear();
        };
        frame(&mut app);
        assert_eq!(
            app.status.as_deref(),
            Some("Nothing exported: the congestion view is not shown.")
        );
        assert!(app.export.is_none());
        assert!(!out.exists());
        // A view drawn later must not pick up the cancelled export.
        app.select(Selection {
            file: 0,
            trace: 0,
            group: Some(0),
        });
        frame(&mut app);
        frame(&mut app);
        assert!(!out.exists());
        let _ = std::fs::remove_file(&out);
    }
}
