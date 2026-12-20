//! The app shell (spec §6.1): files and traces on the left, the selected
//! view (Events, Congestion, Sequence, Multiplexing or Packetization) in the
//! middle, event detail on the right, warnings at the bottom.

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use qlog_core::congestion::{self, CongestionData};
use qlog_core::packetization::{self, Packetization};
use qlog_core::sequence::{self, Alignment, Diagram, Side};
use qlog_core::streams::{self, Multiplex};
use qlog_core::trace::VantagePointType;
use qlog_core::wire::{self, Direction};
use qlog_core::{LoadedFile, Trace, TraceEntry, Warnings};

use crate::event_list::{self, EventList};
use crate::loader::{Job, Loading};
use crate::sequence_view::{self, Pick, Read, ViewState};
use crate::{congestion_view, export, packets_view, streams_view};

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
    Sequence,
    /// Stream multiplexing (spec §6.5).
    Streams,
    /// Packetization (spec §6.6).
    Packets,
}

/// The data of the Multiplexing and Packetization tabs for one direction of
/// one (trace, group), derived together from its wire image (spec §6.5,
/// §6.6), and the wire image's warnings.
struct WireViews {
    wire: Warnings,
    streams: Multiplex,
    packets: Packetization,
}

/// What [`WireViews`] are derived for.
type WireKey = (TraceRef, Direction);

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

/// One (trace, group) of an open file: a lane of the sequence diagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TraceRef {
    file: usize,
    trace: usize,
    group: u32,
}

/// The sequence diagram's lanes, `[client, server]` (spec §6.4).
type Lanes = [Option<TraceRef>; 2];

/// The sequence tab's choices and diagrams (spec §6.4).
#[derive(Default)]
struct SequenceTab {
    /// The selected trace's side when the user picked one; otherwise its
    /// vantage point decides.
    side: Option<Side>,
    /// The (trace, group) on the other lane, for merged mode.
    partner: Option<TraceRef>,
    /// The diagram of the lanes shown, derived when first shown. Another
    /// pair replaces it, dropping its diagram, or its job and so the
    /// result. Closing a file changes the file indices, so it clears this.
    diagram: Option<(Lanes, Derived<Diagram>)>,
    /// The Ticks menu's names for the diagram of those lanes, sorted: built
    /// once, not every frame.
    tick_names: Option<(Lanes, Vec<String>)>,
    view: ViewState,
    /// The lanes `view` was set up for: another pair starts with no manual
    /// offset.
    view_for: Option<Lanes>,
    /// The "Merge with" list for one (trace, group), built once: it is
    /// proportional to the groups of all open files.
    partner_cache: Option<(PartnerKey, Arc<PartnerList>)>,
}

/// What a cached partner list was built for: the trace, and how many files
/// are open and loaded (a file finishing loading adds partners).
type PartnerKey = (TraceRef, usize, usize);

type PartnerList = Vec<(TraceRef, String, bool)>;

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
    /// What a click in the sequence diagram picked: one event, or both ends
    /// of a packet (spec §6.4).
    Pick {
        title: String,
        text: String,
        /// One of the events is in the selected (trace, group), and the
        /// event list has it selected (spec §6.1).
        in_list: bool,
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
    seq: SequenceTab,
    /// The tick names turned on in the sequence view (spec §6.4): none at
    /// first, then for the whole session. A name a trace does not have draws
    /// nothing there.
    ticks_on: BTreeSet<String>,
    /// The direction the Multiplexing and Packetization tabs show: sent at
    /// first, then for the whole session.
    direction: Direction,
    /// Their data for the (trace, group) and direction shown, derived when
    /// first shown. Another key replaces it, dropping its data, or its job
    /// and so the result. Closing a file changes the file indices, so it
    /// clears this.
    wired: Option<(WireKey, Derived<WireViews>)>,
    /// Where a view was drawn this frame, if one was, and its layer.
    view_rect: Option<(egui::Rect, egui::LayerId)>,
    export: Option<Export>,
    shot: Option<Shot>,
    /// The last export's outcome, shown beside the tabs.
    status: Option<String>,
}

/// Height of the scrolling group list under a trace row.
const GROUP_LIST_HEIGHT: f32 = 240.0;

/// Height of the Ticks menu's list of names, past which it scrolls.
const TICKS_MENU_HEIGHT: f32 = 300.0;

/// How much raw text a warning's offset link shows.
const RAW_SNIPPET: usize = 4096;

/// Adds the bundled Hack font as the last fallback of the proportional
/// family: only it has the arrows `→` and `↔` the diagram's text uses, and a
/// system without fonts of its own would show them as missing glyphs.
fn add_arrow_font(ctx: &egui::Context) {
    let hack = egui::FontDefinitions::default().font_data["Hack"].clone();
    ctx.add_font(egui::epaint::text::FontInsert::new(
        "Hack-fallback",
        (*hack).clone(),
        vec![egui::epaint::text::InsertFontFamily {
            family: egui::FontFamily::Proportional,
            priority: egui::epaint::text::FontPriority::Lowest,
        }],
    ));
}

impl App {
    pub fn new(ctx: &egui::Context, paths: Vec<PathBuf>) -> Self {
        add_arrow_font(ctx);
        let mut app = App {
            files: Vec::new(),
            selection: None,
            list: None,
            detail: Detail::None,
            shown_row: None,
            show_about: false,
            tab: Tab::Events,
            seq: SequenceTab::default(),
            ticks_on: BTreeSet::new(),
            direction: Direction::Sent,
            wired: None,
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
        self.seq.side = None;
        self.seq.partner = None;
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
        self.view_rect = Some((rect, congestion_view::layer()));
        if let Some(row) = clicked {
            self.select_picked(row);
        }
    }

    /// Selects `row` in the event list for a pick in a view (spec §6.1). The
    /// detail panel then shows its event, even when it showed that row's raw
    /// text or a sequence pick of it before.
    fn select_picked(&mut self, row: u32) {
        if let Some(list) = &mut self.list {
            list.selected = Some(row);
            self.shown_row = None;
        }
    }

    /// A (trace, group) of an open file, if it is loaded and a trace.
    fn trace_of(&self, r: TraceRef) -> Option<(&Arc<LoadedFile>, &Trace)> {
        let FileState::Loaded(f) = &self.files.get(r.file)?.state else {
            return None;
        };
        match f.traces.get(r.trace)? {
            TraceEntry::Trace(t) => Some((f, t)),
            TraceEntry::Error(_) => None,
        }
    }

    /// The sequence diagram's lanes (spec §6.4): the selected (trace, group)
    /// on its side, the user's pick or else its vantage point, and the
    /// partner, if any, on the other. `Err` says what the user must do first.
    fn sequence_lanes(&self) -> Result<Lanes, &'static str> {
        let sel = self.selection.ok_or("Select a trace on the left.")?;
        let group = sel.group.ok_or(
            "The sequence diagram shows one connection: select one group under the trace.",
        )?;
        let me = TraceRef {
            file: sel.file,
            trace: sel.trace,
            group,
        };
        let (_, t) = self.trace_of(me).ok_or("The trace is not loaded.")?;
        let side = self
            .seq
            .side
            .or_else(|| sequence::side_of(t.meta.vantage_point.as_ref()))
            .ok_or("The vantage point does not say whether this trace is the client or the server: pick its side above.")?;
        let mut lanes = [None, None];
        lanes[side.lane()] = Some(me);
        lanes[1 - side.lane()] = self.seq.partner;
        Ok(lanes)
    }

    /// The sequence diagram of `lanes`, started in the background the first
    /// time it is asked for (spec §5.8).
    fn diagram(&mut self, ctx: &egui::Context, lanes: Lanes) -> Option<&Derived<Diagram>> {
        let mut inputs = [None, None];
        for (input, r) in inputs.iter_mut().zip(lanes) {
            if let Some(r) = r {
                let (f, _) = self.trace_of(r)?;
                *input = Some((Arc::clone(f), r.trace, r.group));
            }
        }
        let shown = &mut self.seq.diagram;
        if shown.as_ref().is_none_or(|(l, _)| *l != lanes) {
            let wake = ctx.clone();
            let job = Job::spawn(
                move || derive_diagram(inputs),
                "internal error while deriving the sequence diagram",
                move || wake.request_repaint(),
            );
            // As for the congestion view: not polled in this call.
            self.seq.tick_names = None;
            return Some(&shown.insert((lanes, Derived::Running(job))).1);
        }
        let (_, entry) = shown.as_mut()?;
        if let Derived::Running(job) = entry
            && let Some(result) = job.poll()
        {
            *entry = match result {
                Ok(d) => Derived::Ready(Arc::new(d)),
                Err(e) => Derived::Failed(e),
            };
            // As for the congestion view: the warnings panel has drawn.
            ctx.request_repaint();
        }
        Some(entry)
    }

    /// Every other (trace, group) of the open files, for "Merge with", with
    /// its label and whether it is a suggested pair (spec §6.4); the
    /// suggested ones first.
    fn partners(&self, me: TraceRef) -> Vec<(TraceRef, String, bool)> {
        let Some((_, mine)) = self.trace_of(me) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (fi, slot) in self.files.iter().enumerate() {
            let FileState::Loaded(f) = &slot.state else {
                continue;
            };
            for (ti, entry) in f.traces.iter().enumerate() {
                let TraceEntry::Trace(t) = entry else {
                    continue;
                };
                for &g in slot.used_groups.get(ti).map_or(&[][..], Vec::as_slice) {
                    let r = TraceRef {
                        file: fi,
                        trace: ti,
                        group: g,
                    };
                    if r != me {
                        let suggested = sequence::suggested_pair(mine, me.group, t, g);
                        out.push((r, lane_label(slot, t, r), suggested));
                    }
                }
            }
        }
        out.sort_by_key(|p| !p.2);
        out
    }

    /// `partners(me)`, rebuilt only when `me` or the loaded files change.
    fn partner_list(&mut self, me: TraceRef) -> Arc<PartnerList> {
        let loaded = self
            .files
            .iter()
            .filter(|f| matches!(f.state, FileState::Loaded(_)))
            .count();
        let key = (me, self.files.len(), loaded);
        if let Some((k, list)) = &self.seq.partner_cache
            && *k == key
        {
            return Arc::clone(list);
        }
        let list = Arc::new(self.partners(me));
        self.seq.partner_cache = Some((key, Arc::clone(&list)));
        list
    }

    /// The side and partner pickers (spec §6.4).
    fn sequence_bar(&mut self, ui: &mut egui::Ui, me: TraceRef) {
        let Some((_, t)) = self.trace_of(me) else {
            return;
        };
        let own = sequence::side_of(t.meta.vantage_point.as_ref());
        let list = self.partner_list(me);
        let mut side = self.seq.side;
        let mut partner = self.seq.partner;
        ui.horizontal_wrapped(|ui| {
            ui.label("This trace is the");
            let auto = own.map_or("? (pick one)".to_owned(), |s| {
                format!("{} (vantage point)", s.name())
            });
            let shown = side.map_or(auto.clone(), |s| s.name().to_owned());
            egui::ComboBox::from_id_salt("sequence side")
                .selected_text(shown)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut side, None, auto);
                    ui.selectable_value(&mut side, Some(Side::Client), "client");
                    ui.selectable_value(&mut side, Some(Side::Server), "server");
                });
            ui.label("Merge with");
            let none = "nothing (one-sided)";
            let shown = partner
                .and_then(|r| {
                    let slot = self.files.get(r.file)?;
                    Some(lane_label(slot, self.trace_of(r)?.1, r))
                })
                .unwrap_or_else(|| none.to_owned());
            // Not a ComboBox: it wraps its list in a ScrollArea of its own,
            // and the list can have thousands of rows, so only those in view
            // are built.
            egui::containers::menu::MenuButton::new(shown).ui(ui, |ui| {
                if ui.selectable_label(partner.is_none(), none).clicked() {
                    partner = None;
                    ui.close();
                }
                let row_height = ui.spacing().interact_size.y.max(
                    ui.text_style_height(&egui::TextStyle::Body)
                        + 2.0 * ui.spacing().button_padding.y,
                );
                egui::ScrollArea::vertical()
                    .id_salt("sequence partners")
                    .max_height(TICKS_MENU_HEIGHT)
                    .show_rows(ui, row_height, list.len(), |ui, range| {
                        for (r, label, suggested) in &list[range] {
                            let text = if *suggested {
                                format!("{label} (suggested)")
                            } else {
                                label.clone()
                            };
                            let row =
                                egui::Button::selectable(partner == Some(*r), text).truncate();
                            if ui.add(row).clicked() {
                                partner = Some(*r);
                                ui.close();
                            }
                        }
                    });
            });
            let theirs = partner
                .and_then(|r| self.trace_of(r))
                .and_then(|(_, t)| sequence::side_of(t.meta.vantage_point.as_ref()));
            if let Some(note) = side_note(side, own, theirs) {
                ui.colored_label(ui.visuals().warn_fg_color, note);
            }
        });
        self.seq.side = side;
        self.seq.partner = partner;
    }

    /// θ, how it was chosen and the manual offset; the match counts; the
    /// tick filter (spec §6.4).
    fn sequence_info(&mut self, ui: &mut egui::Ui, lanes: Lanes, d: &Diagram) {
        let cached = &mut self.seq.tick_names;
        if cached.as_ref().is_some_and(|(l, _)| *l != lanes) {
            *cached = None;
        }
        let (_, names) = cached.get_or_insert_with(|| (lanes, tick_names(d)));
        ui.horizontal_wrapped(|ui| {
            if let Some(a) = d.alignment {
                ui.label(alignment_text(&a));
                ui.label("Manual offset");
                ui.add(
                    egui::DragValue::new(&mut self.seq.view.manual_ms)
                        .speed(0.01)
                        .range(-1e9..=1e9)
                        .suffix(" ms"),
                );
            }
            ticks_menu(ui, names, &mut self.ticks_on);
        });
        if d.is_merged() {
            for (dir, s) in ["client → server", "server → client"].iter().zip(d.stats) {
                ui.label(format!(
                    "{dir}: {} matched, {} never received ({} declared lost), {} received without a send, {} duplicate receives, {} without a packet number",
                    s.matched, s.unreceived, s.lost, s.unsent, s.duplicates, s.unkeyed
                ));
            }
        }
    }

    fn sequence_ui(&mut self, ui: &mut egui::Ui) {
        if let Some(sel) = self.selection
            && let Some(group) = sel.group
        {
            let me = TraceRef {
                file: sel.file,
                trace: sel.trace,
                group,
            };
            self.sequence_bar(ui, me);
        }
        let lanes = match self.sequence_lanes() {
            Ok(l) => l,
            Err(msg) => {
                ui.label(msg);
                return;
            }
        };
        if self.seq.view_for != Some(lanes) {
            self.seq.view = ViewState::default();
            self.seq.view_for = Some(lanes);
        }
        let d = match self.diagram(ui.ctx(), lanes) {
            None => return,
            Some(Derived::Running(_)) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Deriving the sequence diagram…");
                });
                return;
            }
            Some(Derived::Failed(e)) => {
                ui.colored_label(ui.visuals().error_fg_color, e.as_str());
                return;
            }
            Some(Derived::Ready(d)) => Arc::clone(d),
        };
        self.sequence_info(ui, lanes, &d);
        let files = lanes.map(|r| r.and_then(|r| Some((Arc::clone(self.trace_of(r)?.0), r))));
        let titles = [0, 1].map(|lane| {
            let side = if lane == 0 { "client" } else { "server" };
            lanes[lane]
                .and_then(|r| self.trace_of(r))
                .map(|(_, t)| format!("{side}: {}", trace_title(t, lanes[lane])))
                .unwrap_or_default()
        });
        let mut read = |lane: usize, row: u32, what: Read| {
            let (f, r) = files.get(lane)?.as_ref()?;
            let TraceEntry::Trace(t) = f.traces.get(r.trace)? else {
                return None;
            };
            let row = row as usize;
            if row >= t.events.len() {
                return None;
            }
            match what {
                Read::Label => sequence::label(f.event_bytes(t, row)),
                Read::Trigger => sequence::trigger(f.event_bytes(t, row)),
                Read::PathId => t.events.path_id(row).map(|p| p.to_string()),
            }
        };
        let hover = !self.export_pending();
        let (rect, picked, _) = sequence_view::show(
            ui,
            &d,
            &mut self.seq.view,
            &self.ticks_on,
            [&titles[0], &titles[1]],
            hover,
            &mut read,
        );
        self.view_rect = Some((rect, sequence_view::layer()));
        if let Some(p) = picked {
            self.show_pick(lanes, p);
        }
    }

    /// The (trace, group) and direction the Multiplexing and Packetization
    /// tabs show: `None` when no single group is selected, as they show one
    /// connection (spec §3.4).
    fn wire_key(&self) -> Option<WireKey> {
        let sel = self.selection?;
        let r = TraceRef {
            file: sel.file,
            trace: sel.trace,
            group: sel.group?,
        };
        Some((r, self.direction))
    }

    /// The data of the Multiplexing and Packetization tabs for `key`,
    /// started in the background the first time it is asked for (spec
    /// §5.8).
    fn wired(&mut self, ctx: &egui::Context, key: WireKey) -> Option<&Derived<WireViews>> {
        let file = Arc::clone(self.trace_of(key.0)?.0);
        let shown = &mut self.wired;
        if shown.as_ref().is_none_or(|(k, _)| *k != key) {
            let wake = ctx.clone();
            let (r, direction) = key;
            let job = Job::spawn(
                move || derive_wire(&file, r.trace, r.group, direction),
                "internal error while deriving the streams and packets views",
                move || wake.request_repaint(),
            );
            // As for the congestion view: not polled in this call.
            return Some(&shown.insert((key, Derived::Running(job))).1);
        }
        let (_, entry) = shown.as_mut()?;
        if let Derived::Running(job) = entry
            && let Some(result) = job.poll()
        {
            *entry = match result {
                Ok(d) => Derived::Ready(Arc::new(d)),
                Err(e) => Derived::Failed(e),
            };
            // As for the congestion view: the warnings panel has drawn.
            ctx.request_repaint();
        }
        Some(entry)
    }

    /// The Multiplexing or Packetization tab (spec §6.5, §6.6): the
    /// direction toggle, then the view of the selected (trace, group) in that
    /// direction. A pick selects its event in the event list, so the detail
    /// panel shows its JSON and offers "Show in event list" (spec §6.1).
    fn wire_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Direction");
            ui.selectable_value(&mut self.direction, Direction::Sent, "sent");
            ui.selectable_value(&mut self.direction, Direction::Received, "received");
        });
        let Some(key) = self.wire_key() else {
            ui.label("This view shows one connection: select one group under the trace.");
            return;
        };
        let d = match self.wired(ui.ctx(), key) {
            None => return,
            Some(Derived::Running(_)) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Deriving the streams and packets views…");
                });
                return;
            }
            Some(Derived::Failed(e)) => {
                ui.colored_label(ui.visuals().error_fg_color, e.as_str());
                return;
            }
            Some(Derived::Ready(d)) => Arc::clone(d),
        };
        let (r, direction) = key;
        let Some(slot) = self.files.get(r.file) else {
            return;
        };
        let Some((_, t)) = self.trace_of(r) else {
            return;
        };
        let title = format!("{}: {}", trace_title(t, Some(r)), direction.name());
        // The range shown is kept per (trace, group, direction): the file's
        // key, not its index, which closing another file changes.
        let id = egui::Id::unique((
            "qlog-viewer wire range",
            &slot.key,
            r.trace,
            r.group,
            direction,
        ));
        let hover = !self.export_pending();
        let (rect, picked, layer) = if self.tab == Tab::Streams {
            if d.streams.items.is_empty() {
                let none = format!(
                    "This group has no STREAM frames in its {} packets.",
                    direction.name()
                );
                ui.label(none);
                return;
            }
            let (rect, picked, _) =
                streams_view::show(ui, &d.streams, id.with("streams"), &title, hover);
            (rect, picked, streams_view::layer())
        } else {
            if d.packets.packets.is_empty() {
                ui.label(format!(
                    "This group has no {} with a length (raw.length or raw.data).",
                    direction.packet_event()
                ));
                return;
            }
            let (rect, picked, _) =
                packets_view::show(ui, &d.packets, id.with("packets"), &title, hover);
            (rect, picked, packets_view::layer())
        };
        self.view_rect = Some((rect, layer));
        if let Some(row) = picked {
            self.select_picked(row);
        }
    }

    /// A pick in the sequence diagram: the JSON of the event and of the
    /// packet's other end in the detail panel (spec §6.4), and the event in
    /// the selected trace selected in the event list.
    fn show_pick(&mut self, lanes: Lanes, p: Pick) {
        let mut text = String::new();
        let mut title = Vec::new();
        for e in std::iter::once(p.event).chain(p.far) {
            let Some(r) = lanes.get(e.lane).copied().flatten() else {
                continue;
            };
            let Some((f, t)) = self.trace_of(r) else {
                continue;
            };
            if e.row as usize >= t.events.len() {
                continue;
            }
            let side = if e.lane == 0 { "client" } else { "server" };
            title.push(format!("{side} row {}", e.row));
            text.push_str(&format!("// {side}, row {}\n", e.row));
            text.push_str(&qlog_core::detail::pretty(f.event_bytes(t, e.row as usize)));
            text.push_str("\n\n");
        }
        // The lane of the selected (trace, group). Two groups of one trace
        // can be merged, so the group counts too; with "All groups" selected
        // there is no diagram.
        let own = self.selection.and_then(|s| {
            let me = TraceRef {
                file: s.file,
                trace: s.trace,
                group: s.group?,
            };
            lanes.iter().position(|l| *l == Some(me))
        });
        let row = std::iter::once(p.event)
            .chain(p.far)
            .find(|e| Some(e.lane) == own)
            .map(|e| e.row);
        if let (Some(row), Some(list)) = (row, &mut self.list) {
            list.selected = Some(row);
        }
        // So that the detail panel keeps the pick rather than rebuilding the
        // selected row alone.
        self.shown_row = self.list.as_ref().and_then(|l| l.selected);
        self.detail = Detail::Pick {
            title: title.join(" ↔ "),
            text,
            in_list: row.is_some(),
        };
    }

    /// The row "Show in event list" jumps to: the selected row, when the
    /// detail panel shows it (spec §6.1).
    fn list_jump(&self) -> Option<u32> {
        match self.detail {
            Detail::Event { .. } | Detail::Pick { in_list: true, .. } => {
                self.list.as_ref()?.selected
            }
            _ => None,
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
            self.close_file(fi);
        } else if let Some(sel) = clicked {
            self.select(sel);
        }
    }

    /// Closes file `fi`: the selection, the Sequence tab and the data of the
    /// Multiplexing and Packetization tabs start over; the tick names turned
    /// on and the direction stay.
    fn close_file(&mut self, fi: usize) {
        self.files.remove(fi);
        self.seq = SequenceTab::default();
        self.wired = None;
        self.selection = None;
        self.list = None;
        self.detail = Detail::None;
        self.shown_row = None;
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
                // Warnings the sequence diagram found: each lane's in its own
                // file, then the clock alignment's (spec §9.2).
                if let Ok(lanes) = self.sequence_lanes()
                    && let Some((l, Derived::Ready(d))) = &self.seq.diagram
                    && *l == lanes
                {
                    for ((e, r), side) in d.lanes.iter().zip(lanes).zip(["client", "server"]) {
                        let (Some(e), Some(r)) = (e, r) else {
                            continue;
                        };
                        any |= !e.warnings.is_empty();
                        let scope = format!("sequence {side}");
                        if let Some(off) = warning_rows(ui, &scope, &e.warnings) {
                            open_at = Some((r.file, off));
                        }
                    }
                    any |= !d.warnings.is_empty();
                    warning_rows(ui, "clock", &d.warnings);
                }
                // Warnings of the wire image and of the Multiplexing and
                // Packetization views, for the direction they show (spec
                // §9.2).
                if let Some(key) = self.wire_key()
                    && let Some((k, Derived::Ready(d))) = &self.wired
                    && *k == key
                {
                    let scopes = [
                        ("wire", &d.wire),
                        ("streams", &d.streams.warnings),
                        ("packets", &d.packets.warnings),
                    ];
                    for (scope, w) in scopes {
                        any |= !w.is_empty();
                        if let Some(off) = warning_rows(ui, scope, w) {
                            open_at = Some((sel.file, off));
                        }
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
            Detail::Pick { title, text, .. } => (title.clone(), text.as_str()),
        };
        let mut show = false;
        ui.horizontal(|ui| {
            ui.strong(title);
            if ui.small_button("Copy").clicked() {
                ui.ctx().copy_text(text.to_owned());
            }
            if self.list_jump().is_some() && ui.small_button("Show in event list").clicked() {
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
            ui.selectable_value(&mut self.tab, Tab::Sequence, "Sequence");
            ui.selectable_value(&mut self.tab, Tab::Streams, "Multiplexing");
            ui.selectable_value(&mut self.tab, Tab::Packets, "Packetization");
            if let Some(name) = export_name(self.tab) {
                ui.separator();
                if ui.button("Export PNG…").clicked()
                    && let Some(path) = save_dialog("PNG image", "png", name)
                {
                    self.export = Some(Export::Png { path, wait: true });
                }
                if ui.button("Export SVG…").clicked()
                    && let Some(path) = save_dialog("SVG image", "svg", name)
                {
                    self.export = Some(Export::Svg(path));
                }
            }
            if let Some(status) = &self.status {
                ui.label(status.as_str());
            }
        });
        ui.separator();
        match self.tab {
            Tab::Congestion => return self.congestion_ui(ui),
            Tab::Sequence => return self.sequence_ui(ui),
            Tab::Streams | Tab::Packets => return self.wire_ui(ui),
            Tab::Events => {}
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

    /// An export asked for and not written yet: the hover readout stays
    /// off meanwhile, so that a PNG screenshot never has it.
    fn export_pending(&self) -> bool {
        self.export.is_some() || self.shot.is_some()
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
        let Some((rect, layer)) = self.view_rect else {
            if self.export.take().is_some() {
                self.status = Some("Nothing exported: the view is not shown.".into());
            }
            return;
        };
        match self.export.take() {
            None => {}
            Some(Export::Svg(path)) => {
                let shapes = ctx.graphics(|g| {
                    g.get(layer)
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

/// A save dialog for one file type (spec §8), suggesting `name.ext`.
fn save_dialog(kind: &str, ext: &str, name: &str) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title(format!("Export {kind}"))
        .add_filter(kind, &[ext])
        .set_file_name(format!("{name}.{ext}"))
        .save_file()
}

/// The file name an export of `tab` suggests, without its extension; `None`
/// for the event list, which has no export.
fn export_name(tab: Tab) -> Option<&'static str> {
    match tab {
        Tab::Events => None,
        Tab::Congestion => Some("congestion"),
        Tab::Sequence => Some("sequence"),
        Tab::Streams => Some("streams"),
        Tab::Packets => Some("packets"),
    }
}

/// The data of the Multiplexing and Packetization tabs for one direction of
/// group `group` of trace `trace` of `f`, in a background job: the wire
/// image, then each view's data from it (spec §6.5, §6.6). The wire image
/// itself is dropped; its warnings are kept.
fn derive_wire(
    f: &LoadedFile,
    trace: usize,
    group: u32,
    direction: Direction,
) -> Result<WireViews, String> {
    let Some(TraceEntry::Trace(t)) = f.traces.get(trace) else {
        return Err("not a trace".to_owned());
    };
    let w = wire::derive(f, t, group, direction);
    Ok(WireViews {
        streams: streams::multiplex(&w, &t.events),
        packets: packetization::packetize(&w, &t.events),
        wire: w.warnings,
    })
}

/// The names the Ticks menu lists for `d`: every event name of
/// its traces but the four packet events, which are arrows and markers.
fn tick_names(d: &Diagram) -> Vec<String> {
    let packets = [
        "quic:packet_sent",
        "quic:packet_received",
        "quic:packet_dropped",
        "quic:packet_buffered",
    ];
    d.lanes
        .iter()
        .flatten()
        .flat_map(|e| &e.names)
        .filter(|n| !packets.contains(&n.as_str()))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The Ticks menu: **All**, **None** and a checkbox for each
/// of `names`, which turn names on or off in `on`. It stays open until a
/// click outside it, so that several names can be checked, and the names
/// scroll past [`TICKS_MENU_HEIGHT`]. Returns the menu's button and, while
/// the menu is open, where each name's checkbox is.
fn ticks_menu(
    ui: &mut egui::Ui,
    names: &[String],
    on: &mut BTreeSet<String>,
) -> (egui::Response, Option<Vec<egui::Rect>>) {
    use egui::containers::menu::{MenuButton, MenuConfig};
    let config = MenuConfig::new().close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
    let (button, menu) = MenuButton::new("Ticks").config(config).ui(ui, |ui| {
        ui.horizontal(|ui| {
            if ui.button("All").clicked() {
                turn_all(on, names, true);
            }
            if ui.button("None").clicked() {
                turn_all(on, names, false);
            }
        });
        // Rows of equal height: only the visible ones are laid out.
        let row = ui.spacing().interact_size.y;
        egui::ScrollArea::vertical()
            .max_height(TICKS_MENU_HEIGHT)
            .show_rows(ui, row, names.len(), |ui, rows| {
                let mut boxes = Vec::new();
                for name in &names[rows] {
                    let mut checked = on.contains(name);
                    let r = ui.checkbox(&mut checked, name);
                    if r.changed() {
                        turn_all(on, std::slice::from_ref(name), checked);
                    }
                    boxes.push(r.rect);
                }
                boxes
            })
            .inner
    });
    (button, menu.map(|m| m.inner))
}

/// Turns the tick names `names` on or off in `on`; other names stay as they
/// are.
fn turn_all(on: &mut BTreeSet<String>, names: &[String], show: bool) {
    for n in names {
        if show {
            on.insert(n.clone());
        } else {
            on.remove(n);
        }
    }
}

/// The sequence diagram of the lanes' (file, trace, group)s (spec §6.4), in
/// a background job.
fn derive_diagram(lanes: [Option<(Arc<LoadedFile>, usize, u32)>; 2]) -> Result<Diagram, String> {
    let [client, server] = lanes.map(|lane| {
        lane.map(|(f, ti, g)| match f.traces.get(ti) {
            Some(TraceEntry::Trace(t)) => Ok(Arc::new(sequence::derive_endpoint(&f, t, g))),
            _ => Err("not a trace".to_owned()),
        })
        .transpose()
    });
    match (client?, server?) {
        (Some(c), Some(s)) => Ok(Diagram::merged(c, s)),
        (Some(c), None) => Ok(Diagram::one_sided(c, Side::Client)),
        (None, Some(s)) => Ok(Diagram::one_sided(s, Side::Server)),
        (None, None) => Err("no trace selected".to_owned()),
    }
}

/// θ and how it was chosen (spec §6.4), for the line above the diagram.
fn alignment_text(a: &Alignment) -> String {
    let bound = |v: Option<f64>| v.map_or("none".to_owned(), |v| format!("{v:.3}"));
    format!(
        "θ = {:.3} ms: {}. Feasible range [{}, {}] ms.",
        a.theta,
        a.method.describe(),
        bound(a.theta_min),
        bound(a.theta_max)
    )
}

/// A trace's title, or "trace N".
fn trace_title(t: &Trace, r: Option<TraceRef>) -> String {
    t.meta
        .title
        .clone()
        .unwrap_or_else(|| format!("trace {}", r.map_or(0, |r| r.trace) + 1))
}

/// What the bar says when the partner, drawn on the other lane, names the
/// same side as the selected trace: the user's `side` if set, else its own
/// vantage point.
fn side_note(side: Option<Side>, own: Option<Side>, theirs: Option<Side>) -> Option<String> {
    match (side, own, theirs) {
        (Some(m), _, Some(p)) if m == p => Some(format!(
            "This trace is set to {0}, and the partner's vantage point says {0} too.",
            m.name()
        )),
        (None, Some(m), Some(p)) if m == p => {
            Some(format!("Both vantage points say {}.", m.name()))
        }
        _ => None,
    }
}

/// A (trace, group) for the "Merge with" list: file, trace and group.
fn lane_label(slot: &FileSlot, t: &Trace, r: TraceRef) -> String {
    format!(
        "{} · {} · {}",
        file_label(slot),
        trace_title(t, Some(r)),
        event_list::group_name(t, r.group)
    )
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
    fn the_proportional_family_has_the_arrows() {
        let has = |ctx: &egui::Context| {
            ctx.run_ui(Default::default(), |_| {})
                .textures_delta
                .clear();
            ctx.fonts_mut(|f| f.has_glyphs(&egui::FontId::proportional(14.0), "→↔"))
        };
        assert!(!has(&egui::Context::default()));
        let ctx = egui::Context::default();
        add_arrow_font(&ctx);
        assert!(has(&ctx));
    }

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
    fn the_side_note_tells_a_vantage_point_from_the_users_choice() {
        let (c, s) = (Some(Side::Client), Some(Side::Server));
        // Both vantage points name the same side.
        assert_eq!(
            side_note(None, s, s).as_deref(),
            Some("Both vantage points say server.")
        );
        // Opposite vantage points: nothing to say.
        assert_eq!(side_note(None, c, s), None);
        // The user put a client trace on the server lane, and the partner
        // says server: only the partner's vantage point says server.
        assert_eq!(
            side_note(s, c, s).as_deref(),
            Some("This trace is set to server, and the partner's vantage point says server too.")
        );
        // The user's choice and the partner differ: nothing to say.
        assert_eq!(side_note(c, s, s), None);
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
            Some("Nothing exported: the view is not shown.")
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

    /// An app with `paths` open and loaded, the first file focused.
    fn loaded(ctx: &egui::Context, paths: Vec<PathBuf>) -> App {
        let mut app = App::new(ctx, paths);
        let start = std::time::Instant::now();
        while !app
            .files
            .iter()
            .all(|f| matches!(f.state, FileState::Loaded(_)))
        {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out");
            app.poll_loaders(ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        app.focus(0);
        app
    }

    fn ready_diagram(app: &mut App, ctx: &egui::Context, lanes: Lanes) -> Arc<Diagram> {
        let start = std::time::Instant::now();
        loop {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out");
            match app.diagram(ctx, lanes) {
                Some(Derived::Ready(d)) => return Arc::clone(d),
                Some(Derived::Failed(e)) => panic!("{e}"),
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    #[test]
    fn a_picoquic_pair_is_suggested_and_merged_in_the_background() {
        let dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/picoquic/single-path");
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![dir.join("client.qlog"), dir.join("server.qlog")]);
        let client = TraceRef {
            file: 0,
            trace: 0,
            group: 0,
        };
        let server = TraceRef { file: 1, ..client };
        // The client trace alone: one-sided, on the client lane.
        assert_eq!(app.sequence_lanes(), Ok([Some(client), None]));
        // The server trace is the one suggestion: default groups on both,
        // client and server vantage points.
        let partners = app.partners(client);
        assert_eq!(partners.len(), 1);
        assert_eq!((partners[0].0, partners[0].2), (server, true));
        assert_eq!(
            partners[0].1,
            "server.qlog · picoquic-server qlog · (no group_id)"
        );
        app.seq.partner = Some(server);
        let lanes = app.sequence_lanes().unwrap();
        assert_eq!(lanes, [Some(client), Some(server)]);
        let d = ready_diagram(&mut app, &ctx, lanes);
        let a = d.alignment.unwrap();
        assert_eq!(a.method, sequence::Method::Epoch);
        assert!((a.theta + 5.505).abs() < 1e-9, "{a:?}");
        assert_eq!([d.stats[0].matched, d.stats[1].matched], [19, 151]);
        // Cached: asked again, the same diagram.
        assert!(Arc::ptr_eq(&d, &ready_diagram(&mut app, &ctx, lanes)));
        // The user can put the client trace on the server lane.
        app.seq.side = Some(Side::Server);
        assert_eq!(app.sequence_lanes(), Ok([Some(server), Some(client)]));
        // Another selection starts over: one-sided, sides from vantage points.
        app.select(Selection {
            file: 1,
            trace: 0,
            group: Some(0),
        });
        assert_eq!(app.sequence_lanes(), Ok([None, Some(server)]));
    }

    #[test]
    fn the_partner_list_is_built_once_per_selection_however_many_groups() {
        let dir = std::env::temp_dir().join(format!(
            "qlog-viewer-{}-many_groups_partners",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("many.qlog");
        let events: Vec<String> = (0..3000)
            .map(|g| {
                format!(
                    r#"{{"time":{g},"name":"quic:packet_sent","group_id":"g{g}","data":{{"header":{{"packet_type":"1RTT","packet_number":1}}}}}}"#
                )
            })
            .collect();
        std::fs::write(
            &path,
            format!(
                r#"{{"file_schema":"urn:ietf:params:qlog:file:contained","serialization_format":"application/qlog+json","traces":[{{"events":[{}]}}]}}"#,
                events.join(",")
            ),
        )
        .unwrap();
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![path]);
        let groups = app.files[0].used_groups[0].clone();
        assert_eq!(groups.len(), 3000);
        let me = |group| TraceRef {
            file: 0,
            trace: 0,
            group,
        };
        let first = app.partner_list(me(groups[0]));
        assert_eq!(first.len(), 2999);
        // Frames later: the same list, not a rebuilt one.
        assert!(Arc::ptr_eq(&first, &app.partner_list(me(groups[0]))));
        // Another group of the same trace: rebuilt.
        let second = app.partner_list(me(groups[1]));
        assert!(!Arc::ptr_eq(&first, &second));
        // Closing the file clears it.
        app.close_file(0);
        assert!(app.seq.partner_cache.is_none());
        drop(app);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_pick_shows_both_ends_and_can_jump_to_its_row_in_the_event_list() {
        let dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/picoquic/single-path");
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![dir.join("client.qlog"), dir.join("server.qlog")]);
        let client = TraceRef {
            file: 0,
            trace: 0,
            group: 0,
        };
        app.seq.partner = Some(TraceRef { file: 1, ..client });
        let lanes = app.sequence_lanes().unwrap();
        let d = ready_diagram(&mut app, &ctx, lanes);
        // The first server → client packet: anchored on the server lane.
        let a = d.arrows[1][0];
        let far = a.far.unwrap();
        let ev = |lane, row| sequence_view::EventRef { lane, row };
        app.show_pick(
            lanes,
            Pick {
                event: ev(1, a.row),
                far: Some(ev(0, far.row)),
            },
        );
        let Detail::Pick { title, text, .. } = &app.detail else {
            panic!("no pick shown")
        };
        assert_eq!(
            title,
            &format!("server row {} ↔ client row {}", a.row, far.row)
        );
        assert!(text.contains("quic:packet_sent") && text.contains("quic:packet_received"));
        // The client end is in the selected trace: the event list selects it,
        // and the detail panel does not rebuild it over the pick.
        let selected = app.list.as_ref().and_then(|l| l.selected);
        assert_eq!(selected, Some(far.row));
        assert_eq!(row_to_show(selected, app.shown_row), None);
        // "Show in event list" goes to that row.
        assert_eq!(app.list_jump(), Some(far.row));
        // A server event alone is not in the selected trace: no jump, even
        // though the event list still has a row selected.
        app.show_pick(
            lanes,
            Pick {
                event: ev(1, a.row),
                far: None,
            },
        );
        assert!(matches!(app.detail, Detail::Pick { in_list: false, .. }));
        assert_eq!(app.list_jump(), None);
    }

    #[test]
    fn merging_two_groups_of_one_trace_selects_the_row_of_the_selected_group() {
        let dir = std::env::temp_dir().join(format!(
            "qlog-viewer-{}-two_groups_of_one_trace",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("groups.qlog");
        // One trace, no vantage point; group "a" sends 1-RTT #1 (row 0) and
        // group "b" receives it (row 1).
        std::fs::write(
            &path,
            r#"{"file_schema":"urn:ietf:params:qlog:file:contained","serialization_format":"application/qlog+json","traces":[{"events":[
{"time":1,"name":"quic:packet_sent","group_id":"a","data":{"header":{"packet_type":"1RTT","packet_number":1}}},
{"time":2,"name":"quic:packet_received","group_id":"b","data":{"header":{"packet_type":"1RTT","packet_number":1}}}]}]}"#,
        )
        .unwrap();
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![path]);
        let [a, b] = app.files[0].used_groups[0][..] else {
            panic!("two groups expected")
        };
        // Group "b" selected, on the server lane; group "a" is the client.
        app.select(Selection {
            file: 0,
            trace: 0,
            group: Some(b),
        });
        app.seq.side = Some(Side::Server);
        let client = TraceRef {
            file: 0,
            trace: 0,
            group: a,
        };
        app.seq.partner = Some(client);
        let lanes = app.sequence_lanes().unwrap();
        assert_eq!(lanes, [Some(client), Some(TraceRef { group: b, ..client })]);
        let d = ready_diagram(&mut app, &ctx, lanes);
        assert_eq!(d.stats[0].matched, 1);
        let ev = |lane, row| sequence_view::EventRef { lane, row };
        app.show_pick(
            lanes,
            Pick {
                event: ev(0, 0),
                far: Some(ev(1, 1)),
            },
        );
        // The receive, in group "b", not the send in group "a".
        assert_eq!(app.list.as_ref().and_then(|l| l.selected), Some(1));
        assert_eq!(app.list_jump(), Some(1));
        drop(app); // release the file mapping before deleting the file
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ticks_start_off_and_the_names_turned_on_last_the_session() {
        let dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/picoquic/single-path");
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![dir.join("client.qlog"), dir.join("server.qlog")]);
        app.tab = Tab::Sequence;
        let frame = |app: &mut App| {
            let mut full = ctx.run_ui(Default::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| app.central_ui(ui));
            });
            full.textures_delta.clear();
        };
        assert!(app.ticks_on.is_empty());
        let lanes = app.sequence_lanes().unwrap();
        let d = ready_diagram(&mut app, &ctx, lanes);
        frame(&mut app);
        assert_eq!(app.seq.view_for, Some(lanes));
        // The menu lists the client's names but the packet events.
        let names = tick_names(&d);
        let has = |n: &str| names.iter().any(|x| x == n);
        assert!(has("quic:recovery_metrics_updated") && has("loglevel:info"));
        assert!(!has("quic:packet_sent") && !has("quic:packet_received"));
        // All, then one more name that only another trace might have.
        turn_all(&mut app.ticks_on, &names, true);
        app.ticks_on.insert("x:elsewhere".into());
        let on = app.ticks_on.clone();
        assert_eq!(on.len(), names.len() + 1);
        // Another selection is a new lanes pair: the view starts over, the
        // names turned on stay on.
        app.select(Selection {
            file: 1,
            trace: 0,
            group: Some(0),
        });
        let server = app.sequence_lanes().unwrap();
        ready_diagram(&mut app, &ctx, server);
        frame(&mut app);
        assert_eq!(app.seq.view_for, Some(server));
        assert_eq!(app.ticks_on, on);
        // Closing a file resets the tab, not the names turned on.
        app.close_file(1);
        assert_eq!((app.files.len(), app.seq.view_for), (1, None));
        assert_eq!(app.ticks_on, on);
        // None turns off this diagram's names only.
        turn_all(&mut app.ticks_on, &names, false);
        assert_eq!(app.ticks_on, BTreeSet::from(["x:elsewhere".to_owned()]));
    }

    /// Every text the frame drew, with its rect.
    fn drawn_texts(out: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        fn walk(s: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match s {
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                egui::Shape::Text(t) => out.push((
                    t.galley.text().to_owned(),
                    t.galley.rect.translate(t.pos.to_vec2()),
                )),
                _ => {}
            }
        }
        let mut out_v = Vec::new();
        for c in &out.shapes {
            walk(&c.shape, &mut out_v);
        }
        out_v
    }

    #[test]
    fn a_sequence_warning_opens_the_raw_text_of_the_lanes_own_file() {
        let dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/picoquic/single-path");
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![dir.join("client.qlog"), dir.join("server.qlog")]);
        // The client file is the selected one.
        assert_eq!(app.selection.map(|s| s.file), Some(0));
        app.seq.partner = Some(TraceRef {
            file: 1,
            trace: 0,
            group: 0,
        });
        let lanes = app.sequence_lanes().unwrap();
        assert!(lanes[0].is_some() && lanes[1].is_some());
        let d = ready_diagram(&mut app, &ctx, lanes);
        let server = lanes[1].unwrap();
        assert_eq!(server.file, 1);
        let (_, entry) = d.lanes[1]
            .as_ref()
            .unwrap()
            .warnings
            .iter()
            .next()
            .expect("the server trace has a DropTrigger warning");
        let offset = entry.offsets[0];
        let frame = |app: &mut App, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                time: Some(ctx.input(|i| i.time) + 0.1),
                events,
                ..Default::default()
            };
            let mut full = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| app.warnings_ui(ui));
            });
            full.textures_delta.clear();
            drawn_texts(&full)
        };
        let texts = frame(&mut app, vec![]);
        assert!(
            texts
                .iter()
                .any(|(t, _)| t.starts_with("[sequence server]")),
            "{texts:?}"
        );
        let link = format!("@{offset}");
        // The link follows the message in one wrapped row: the galley spans
        // the row, and the link is at its end.
        let row = texts
            .iter()
            .find(|(t, _)| *t == link)
            .unwrap_or_else(|| panic!("no {link} in {texts:?}"))
            .1;
        let at = egui::pos2(row.max.x - 4.0, row.center().y);
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(&mut app, vec![egui::Event::PointerMoved(at), button(true)]);
        frame(&mut app, vec![button(false)]);
        let snippet = |fi: usize| {
            let FileState::Loaded(f) = &app.files[fi].state else {
                panic!("not loaded");
            };
            let b = f.bytes();
            let start = (offset as usize).min(b.len());
            let end = (start + RAW_SNIPPET).min(b.len());
            String::from_utf8_lossy(&b[start..end]).into_owned()
        };
        assert_ne!(snippet(0), snippet(1));
        let Detail::Raw { offset: got, text } = &app.detail else {
            panic!("the link opened nothing");
        };
        assert_eq!(*got, offset);
        assert_eq!(*text, snippet(1));
    }

    #[test]
    fn finishing_a_sequence_job_requests_a_repaint() {
        let dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/picoquic/single-path");
        // The loader gets its own context, so its late wake-up cannot be
        // taken for the job's.
        let load_ctx = egui::Context::default();
        let ctx = egui::Context::default();
        let mut app = App::new(
            &load_ctx,
            vec![dir.join("client.qlog"), dir.join("server.qlog")],
        );
        let start = std::time::Instant::now();
        let timed_out = || assert!(start.elapsed() < Duration::from_secs(10), "timed out");
        let settle = || {
            for _ in 0..5 {
                ctx.run_ui(Default::default(), |_| {})
                    .textures_delta
                    .clear();
            }
            assert!(!ctx.has_requested_repaint());
        };
        while !app
            .files
            .iter()
            .all(|f| matches!(f.state, FileState::Loaded(_)))
        {
            timed_out();
            app.poll_loaders(&load_ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        settle();
        app.focus(0);
        let lanes = app.sequence_lanes().unwrap();
        assert!(matches!(
            app.diagram(&ctx, lanes),
            Some(Derived::Running(_))
        ));
        // Only the job's own wake-up can raise a request now. It comes after
        // the result is sent, so the result is ready when it appears.
        while !ctx.has_requested_repaint() {
            timed_out();
            std::thread::sleep(Duration::from_millis(5));
        }
        settle();
        assert!(matches!(app.diagram(&ctx, lanes), Some(Derived::Ready(_))));
        assert!(ctx.has_requested_repaint());
    }

    #[test]
    fn the_tick_names_are_built_once_per_diagram() {
        let dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/picoquic/single-path");
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![dir.join("client.qlog"), dir.join("server.qlog")]);
        app.tab = Tab::Sequence;
        let frame = |app: &mut App| {
            let mut full = ctx.run_ui(Default::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| app.central_ui(ui));
            });
            full.textures_delta.clear();
        };
        let lanes = app.sequence_lanes().unwrap();
        ready_diagram(&mut app, &ctx, lanes);
        frame(&mut app);
        let (l, names) = app.seq.tick_names.as_mut().expect("built with the diagram");
        assert_eq!(*l, lanes);
        assert!(!names.is_empty());
        // A marker that a rebuild would remove survives further frames.
        names.push("marker".into());
        frame(&mut app);
        frame(&mut app);
        assert!(
            app.seq
                .tick_names
                .as_ref()
                .unwrap()
                .1
                .contains(&"marker".to_owned())
        );
        // Another pair gets its own names.
        app.select(Selection {
            file: 1,
            trace: 0,
            group: Some(0),
        });
        let server = app.sequence_lanes().unwrap();
        ready_diagram(&mut app, &ctx, server);
        frame(&mut app);
        let (l, names) = app.seq.tick_names.as_ref().unwrap();
        assert_eq!(*l, server);
        assert!(!names.contains(&"marker".to_owned()));
    }

    #[test]
    fn the_ticks_menu_stays_open_while_names_are_checked() {
        let ctx = egui::Context::default();
        let names = ["a:x", "b:y", "c:z"].map(String::from);
        let mut on = BTreeSet::new();
        let mut frame = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                time: Some(ctx.input(|i| i.time) + 0.1),
                events,
                ..Default::default()
            };
            let mut got = None;
            let mut full = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let (button, boxes) = ticks_menu(ui, &names, &mut on);
                    got = Some((button.rect.center(), boxes));
                });
            });
            full.textures_delta.clear();
            got.unwrap()
        };
        // The two frames of a click at `at`: press, then release.
        let click = |at: egui::Pos2| {
            let button = |pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            [
                vec![egui::Event::PointerMoved(at), button(true)],
                vec![button(false)],
            ]
        };
        let (at, boxes) = frame(vec![]);
        assert_eq!(boxes, None);
        for events in click(at) {
            frame(events);
        }
        let boxes = frame(vec![]).1.expect("the menu opens");
        assert_eq!(boxes.len(), 3);
        // Two names checked one after the other: the menu stays open.
        for events in click(boxes[1].center()) {
            frame(events);
        }
        let boxes = frame(vec![]).1.expect("open after one name");
        for events in click(boxes[2].center()) {
            frame(events);
        }
        frame(vec![]).1.expect("open after two names");
        drop(frame);
        assert_eq!(on, BTreeSet::from(["b:y".to_owned(), "c:z".to_owned()]));
    }

    #[test]
    fn a_new_sequence_job_is_running_until_a_later_call() {
        // A job without lanes fails at once: its result can be sent before
        // the call that starts it returns. As for the congestion view, that
        // call still reports it running, and a later call picks the result
        // up. One job at a time, so at most one worker thread is alive.
        let ctx = egui::Context::default();
        let mut app = App::new(&ctx, vec![]);
        let start = std::time::Instant::now();
        for _ in 0..1000 {
            app.seq.diagram = None;
            let started = app.diagram(&ctx, [None, None]);
            assert!(matches!(started, Some(Derived::Running(_))));
            while !matches!(app.diagram(&ctx, [None, None]), Some(Derived::Failed(_))) {
                assert!(start.elapsed() < Duration::from_secs(10), "timed out");
                std::thread::yield_now();
            }
        }
    }

    #[test]
    fn only_the_shown_lanes_pair_keeps_its_diagram() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/edge/congestion.qlog");
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![fixture]);
        let a = app.sequence_lanes().unwrap();
        // The same trace on the other lane: another pair.
        let b = [a[1], a[0]];
        assert_ne!(a, b);
        let stored = |app: &App| {
            app.seq
                .diagram
                .as_ref()
                .map(|(l, d)| (*l, matches!(d, Derived::Running(_))))
        };
        ready_diagram(&mut app, &ctx, a);
        assert_eq!(stored(&app), Some((a, false)));
        app.diagram(&ctx, b);
        assert_eq!(stored(&app), Some((b, true)));
        app.diagram(&ctx, a);
        assert_eq!(stored(&app), Some((a, true)));
    }

    #[test]
    fn svg_export_writes_the_sequence_view() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/edge/congestion.qlog");
        let out = std::env::temp_dir().join(format!(
            "qlog-viewer-{}-sequence_export.svg",
            std::process::id()
        ));
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![fixture]);
        // A server trace alone.
        let lanes = app.sequence_lanes().unwrap();
        assert!(lanes[0].is_none() && lanes[1].is_some());
        ready_diagram(&mut app, &ctx, lanes);
        app.tab = Tab::Sequence;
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
        assert!(svg.contains(">one-sided</tspan>"), "not the sequence view");
        assert!(svg.contains(">server: congestion</tspan>"));
    }

    #[test]
    fn the_hover_readout_is_off_until_a_png_export_is_written() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/edge/congestion.qlog");
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![fixture]);
        let lanes = app.sequence_lanes().unwrap();
        ready_diagram(&mut app, &ctx, lanes);
        app.tab = Tab::Sequence;
        assert!(!app.export_pending());
        app.export = Some(Export::Png {
            path: std::env::temp_dir().join("never-written.png"),
            wait: true,
        });
        let frame = |app: &mut App| {
            let mut full = ctx.run_ui(Default::default(), |ui| {
                app.view_rect = None;
                egui::CentralPanel::default().show(ui, |ui| app.central_ui(ui));
                app.finish_export(ui.ctx());
            });
            full.textures_delta.clear();
        };
        // The frame that waits, then the one that asks for the screenshot,
        // then the frames until it arrives: off in each.
        for _ in 0..3 {
            frame(&mut app);
            assert!(app.export_pending());
        }
        assert!(app.export.is_none() && app.shot.is_some());
        app.shot = None;
        assert!(!app.export_pending());
    }

    /// The data of the Multiplexing and Packetization tabs for `key`, once
    /// derived.
    fn ready_wire(app: &mut App, ctx: &egui::Context, key: WireKey) -> Arc<WireViews> {
        let start = std::time::Instant::now();
        loop {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out");
            match app.wired(ctx, key) {
                Some(Derived::Ready(d)) => return Arc::clone(d),
                Some(Derived::Failed(e)) => panic!("{e}"),
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    fn edge(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/edge")
            .join(name)
    }

    #[test]
    fn exports_suggest_a_name_per_view() {
        assert_eq!(export_name(Tab::Events), None);
        assert_eq!(export_name(Tab::Congestion), Some("congestion"));
        assert_eq!(export_name(Tab::Sequence), Some("sequence"));
        assert_eq!(export_name(Tab::Streams), Some("streams"));
        assert_eq!(export_name(Tab::Packets), Some("packets"));
    }

    #[test]
    fn only_the_direction_shown_keeps_its_streams_and_packets_data() {
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![edge("http3.qlog")]);
        assert_eq!(app.direction, Direction::Sent);
        let sent = app.wire_key().unwrap();
        assert!(matches!(app.wired(&ctx, sent), Some(Derived::Running(_))));
        let d = ready_wire(&mut app, &ctx, sent);
        // One packet with three STREAM frames, and the h3 row.
        assert_eq!((d.streams.items.len(), d.packets.packets.len()), (3, 1));
        assert!(d.packets.has_h3);
        // Cached: asked again, the same data.
        assert!(Arc::ptr_eq(&d, &ready_wire(&mut app, &ctx, sent)));
        // The other direction replaces it.
        app.direction = Direction::Received;
        let received = app.wire_key().unwrap();
        assert_eq!(received, (sent.0, Direction::Received));
        assert!(matches!(
            app.wired(&ctx, received),
            Some(Derived::Running(_))
        ));
        let r = ready_wire(&mut app, &ctx, received);
        assert_eq!(r.streams.total, 550.0);
        assert!(app.wired.as_ref().is_some_and(|(k, _)| *k == received));
        // All groups: no single connection, so no key.
        app.select(Selection {
            file: 0,
            trace: 0,
            group: None,
        });
        assert_eq!(app.wire_key(), None);
        // Closing the file drops the data; the direction stays.
        app.close_file(0);
        assert!(app.wired.is_none());
        assert_eq!(app.direction, Direction::Received);
    }

    #[test]
    fn a_new_wire_job_is_running_until_a_later_call() {
        // As for the sequence view: even when the worker is done before the
        // call that starts it returns, that call reports it running.
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![edge("lengths.qlog")]);
        let key = app.wire_key().unwrap();
        for _ in 0..200 {
            app.wired = None;
            assert!(matches!(app.wired(&ctx, key), Some(Derived::Running(_))));
            ready_wire(&mut app, &ctx, key);
        }
    }

    #[test]
    fn the_wire_warnings_show_under_their_own_scopes() {
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![edge("lengths.qlog")]);
        let key = app.wire_key().unwrap();
        let d = ready_wire(&mut app, &ctx, key);
        // A packet without a length, and a STREAM frame without raw.length.
        assert!(!d.wire.is_empty() && !d.streams.warnings.is_empty());
        let warnings = |app: &mut App| {
            let mut full = ctx.run_ui(Default::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| app.warnings_ui(ui));
            });
            full.textures_delta.clear();
            drawn_texts(&full)
        };
        let texts = warnings(&mut app);
        for scope in ["[wire]", "[streams]"] {
            assert!(
                texts.iter().any(|(t, _)| t.starts_with(scope)),
                "no {scope} in {texts:?}"
            );
        }
        // Not under the other direction, whose data is not derived.
        app.direction = Direction::Received;
        let texts = warnings(&mut app);
        assert!(!texts.iter().any(|(t, _)| t.starts_with("[wire]")));
    }

    #[test]
    fn the_packets_warnings_show_under_their_scope() {
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![edge("http3.qlog")]);
        app.direction = Direction::Received;
        let key = app.wire_key().unwrap();
        // An HTTP/3 frame without a length.
        assert!(!ready_wire(&mut app, &ctx, key).packets.warnings.is_empty());
        let mut full = ctx.run_ui(Default::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| app.warnings_ui(ui));
        });
        full.textures_delta.clear();
        let texts = drawn_texts(&full);
        assert!(
            texts.iter().any(|(t, _)| t.starts_with("[packets]")),
            "no [packets] in {texts:?}"
        );
    }

    #[test]
    fn the_zoomed_range_is_kept_per_direction_and_across_closing_another_file() {
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![edge("lengths.qlog"), edge("http3.qlog")]);
        app.focus(1);
        app.tab = Tab::Packets;
        let sel = app.selection.unwrap();
        // The file's key, which closing the other file does not change.
        let file_key = app.files[1].key.clone();
        let range = |direction| -> (f64, f64) {
            let id = egui::Id::unique((
                "qlog-viewer wire range",
                &file_key,
                sel.trace,
                sel.group.unwrap(),
                direction,
            ))
            .with("packets");
            ctx.data(|d| d.get_temp(id))
                .expect("range Id matches the wire range Id in app.rs")
        };
        let show = |app: &mut App, events: Vec<egui::Event>| {
            let key = app.wire_key().unwrap();
            ready_wire(app, &ctx, key);
            wire_frame(app, &ctx, events);
        };
        show(&mut app, vec![]);
        show(&mut app, vec![]);
        let (rect, _) = app.view_rect.expect("the view is shown");
        let rows = crate::bytes_view::rows(rect);
        let at = egui::pos2(rows.center().x, rows.top() + packets_view::ROW / 2.0);
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, 300.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Default::default(),
        };
        let opening = range(Direction::Sent);
        for _ in 0..3 {
            show(&mut app, vec![egui::Event::PointerMoved(at), wheel.clone()]);
        }
        // egui smooths a wheel over frames: let all of it arrive.
        for _ in 0..10 {
            show(&mut app, vec![]);
        }
        let zoomed = range(Direction::Sent);
        assert!(
            zoomed.1 - zoomed.0 < (opening.1 - opening.0) * 0.9,
            "{zoomed:?}"
        );
        // The other direction opens on its own range, not on this one.
        app.direction = Direction::Received;
        show(&mut app, vec![]);
        show(&mut app, vec![]);
        let key = app.wire_key().unwrap();
        let total = ready_wire(&mut app, &ctx, key).packets.total;
        assert_eq!(
            range(Direction::Received),
            crate::bytes_view::opening(total)
        );
        assert_ne!(range(Direction::Received), zoomed);
        assert_eq!(range(Direction::Sent), zoomed);
        // Back: the zoomed range is kept, and so it is when another file
        // closes and this one changes its index.
        app.direction = Direction::Sent;
        show(&mut app, vec![]);
        assert_eq!(range(Direction::Sent), zoomed);
        app.close_file(0);
        app.focus(0);
        show(&mut app, vec![]);
        show(&mut app, vec![]);
        assert_eq!(range(Direction::Sent), zoomed);
    }

    /// One frame with the detail panel and the central panel in an 800 ×
    /// 600 window, 0.1 s after the last, then any export.
    fn wire_frame(app: &mut App, ctx: &egui::Context, events: Vec<egui::Event>) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            time: Some(ctx.input(|i| i.time) + 0.1),
            events,
            ..Default::default()
        };
        let mut full = ctx.run_ui(input, |ui| {
            app.view_rect = None;
            egui::Panel::right("detail").show(ui, |ui| app.detail_ui(ui));
            egui::CentralPanel::default().show(ui, |ui| app.central_ui(ui));
            app.finish_export(ui.ctx());
        });
        full.textures_delta.clear();
    }

    /// An app showing `http3.qlog`'s Packetization tab, and a point in its
    /// one packet, which spans the opening range but its margin.
    fn packets_shown(ctx: &egui::Context) -> (App, egui::Pos2) {
        let mut app = loaded(ctx, vec![edge("http3.qlog")]);
        app.tab = Tab::Packets;
        let key = app.wire_key().unwrap();
        ready_wire(&mut app, ctx, key);
        wire_frame(&mut app, ctx, vec![]);
        wire_frame(&mut app, ctx, vec![]);
        let (rect, layer) = app.view_rect.expect("the view is shown");
        assert_eq!(layer, packets_view::layer());
        let rows = crate::bytes_view::rows(rect);
        let at = egui::pos2(
            rows.left() + rows.width() * 0.4,
            rows.top() + packets_view::ROW / 2.0,
        );
        (app, at)
    }

    /// A click at `at`, then a frame to show what it picked.
    fn wire_click(app: &mut App, ctx: &egui::Context, at: egui::Pos2) {
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let moved = egui::Event::PointerMoved(at);
        wire_frame(app, ctx, vec![moved.clone()]);
        wire_frame(app, ctx, vec![moved.clone(), button(true)]);
        wire_frame(app, ctx, vec![moved, button(false)]);
        wire_frame(app, ctx, vec![]);
    }

    #[test]
    fn a_pick_in_the_packets_view_shows_its_event_and_can_jump_to_it() {
        let ctx = egui::Context::default();
        let (mut app, at) = packets_shown(&ctx);
        wire_click(&mut app, &ctx, at);
        // The packet_sent is row 5 of the trace: the event list selects it,
        // and the detail panel shows its JSON.
        assert_eq!(app.list.as_ref().and_then(|l| l.selected), Some(5));
        let Detail::Event { row, text } = &app.detail else {
            panic!("no event shown")
        };
        assert_eq!(*row, 5);
        assert!(text.contains("quic:packet_sent"));
        assert_eq!(app.list_jump(), Some(5));
    }

    #[test]
    fn picking_the_same_bar_again_shows_its_event_again() {
        let ctx = egui::Context::default();
        let (mut app, at) = packets_shown(&ctx);
        wire_click(&mut app, &ctx, at);
        assert!(matches!(app.detail, Detail::Event { row: 5, .. }));
        // The detail panel turns to a raw snippet, as a warning link does,
        // while row 5 stays selected.
        app.detail = Detail::Raw {
            offset: 0,
            text: String::new(),
        };
        wire_frame(&mut app, &ctx, vec![]);
        assert!(matches!(app.detail, Detail::Raw { .. }));
        // A second click on the same packet shows its event again.
        wire_click(&mut app, &ctx, at);
        let Detail::Event { row, .. } = &app.detail else {
            panic!("no event shown")
        };
        assert_eq!(*row, 5);
    }

    #[test]
    fn a_pick_of_the_row_already_selected_shows_its_event_again() {
        // The path every view's pick takes, the congestion view's marker
        // clicks included.
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![edge("http3.qlog")]);
        app.select_picked(5);
        wire_frame(&mut app, &ctx, vec![]);
        assert!(matches!(app.detail, Detail::Event { row: 5, .. }));
        for other in [
            Detail::Raw {
                offset: 0,
                text: String::new(),
            },
            Detail::Pick {
                title: "client row 5".to_owned(),
                text: String::new(),
                in_list: true,
            },
        ] {
            app.detail = other;
            wire_frame(&mut app, &ctx, vec![]);
            assert!(!matches!(app.detail, Detail::Event { .. }));
            app.select_picked(5);
            wire_frame(&mut app, &ctx, vec![]);
            assert!(matches!(app.detail, Detail::Event { row: 5, .. }));
        }
    }

    #[test]
    fn svg_export_writes_the_streams_and_packets_views() {
        let ctx = egui::Context::default();
        let mut app = loaded(&ctx, vec![edge("http3.qlog")]);
        let key = app.wire_key().unwrap();
        ready_wire(&mut app, &ctx, key);
        for (tab, text) in [
            (Tab::Streams, ">frames</tspan>"),
            (Tab::Packets, ">HTTP/3</tspan>"),
        ] {
            let out = std::env::temp_dir().join(format!(
                "qlog-viewer-{}-{}_export.svg",
                std::process::id(),
                export_name(tab).unwrap()
            ));
            app.tab = tab;
            app.export = Some(Export::Svg(out.clone()));
            wire_frame(&mut app, &ctx, vec![]);
            wire_frame(&mut app, &ctx, vec![]);
            assert!(app.export.is_none());
            let svg = std::fs::read_to_string(&out).unwrap();
            std::fs::remove_file(&out).unwrap();
            assert!(svg.contains(text), "{tab:?}: no {text}");
            assert!(svg.contains(">http3: sent</tspan>"), "{tab:?}: no title");
        }
    }
}
