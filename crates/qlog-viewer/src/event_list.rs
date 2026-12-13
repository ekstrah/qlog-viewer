//! The event list (spec §6.2): a virtual-scrolling table of one (trace, group),
//! or all groups of a trace, with name, time-range and path_id filters.

use egui_extras::{Column, TableBuilder};
use qlog_core::filter::{self, EventFilter, PathFilter};
use qlog_core::{LoadedFile, Trace};

/// Namespace sections of the name filter, in display order (spec §6.2).
pub const NAMESPACES: [&str; 6] = ["quic", "http3", "http", "loglevel", "simulation", "other"];

/// The filter section a name belongs to.
pub fn namespace_of(name: &str) -> &'static str {
    match name.split_once(':').map(|(ns, _)| ns) {
        Some("quic") => "quic",
        Some("http3") => "http3",
        Some("http") => "http",
        Some("loglevel") => "loglevel",
        Some("simulation") => "simulation",
        _ => "other",
    }
}

/// Parses the time-range fields. Empty means unbounded; `None` means invalid.
pub fn parse_range(from: &str, to: &str) -> Option<Option<(f64, f64)>> {
    let bound = |s: &str, unbounded: f64| -> Option<f64> {
        let s = s.trim();
        if s.is_empty() {
            Some(unbounded)
        } else {
            s.parse::<f64>().ok().filter(|v| v.is_finite())
        }
    };
    let lo = bound(from, f64::NEG_INFINITY)?;
    let hi = bound(to, f64::INFINITY)?;
    let unbounded = lo == f64::NEG_INFINITY && hi == f64::INFINITY;
    Some((!unbounded).then_some((lo, hi)))
}

/// A group's display name (main-schema-15 §7.3): index 0 is the default
/// group of events without a `group_id`; an explicit empty `group_id` is its
/// own group (spec §3.4).
pub fn group_name(trace: &Trace, group: u32) -> &str {
    match trace.groups.get(group as usize).map(String::as_str) {
        _ if group == 0 => "(no group_id)",
        Some("") => "(empty group_id)",
        Some(s) => s,
        None => "?",
    }
}

pub struct EventList {
    filter: EventFilter,
    rows: Vec<u32>,
    counts: Vec<u64>,
    /// Name ids with events in this group (or all groups), per namespace section.
    sections: Vec<(&'static str, Vec<usize>)>,
    paths: Vec<u32>,
    /// Display times are relative to the first event shown (spec §5.6).
    start: f64,
    time_from: String,
    time_to: String,
    range_valid: bool,
    /// The selected event, as a row of the trace's index.
    pub selected: Option<u32>,
    scroll_to: Option<usize>,
}

impl EventList {
    pub fn new(trace: &Trace, group: Option<u32>) -> Self {
        let ix = &trace.events;
        let counts = filter::name_counts(ix, group);
        let sections = NAMESPACES
            .iter()
            .map(|&ns| {
                let ids = (0..ix.names.len())
                    .filter(|&i| counts[i] > 0 && namespace_of(&ix.names[i]) == ns)
                    .collect();
                (ns, ids)
            })
            .collect();
        let filter = EventFilter::all(ix, group);
        EventList {
            rows: filter::filter_rows(ix, &filter),
            filter,
            counts,
            sections,
            paths: filter::path_ids(ix, group),
            start: filter::group_start(ix, group).unwrap_or(0.0),
            time_from: String::new(),
            time_to: String::new(),
            range_valid: true,
            selected: None,
            scroll_to: None,
        }
    }

    /// Scrolls the table to the selected event, if it passes the filter.
    pub fn show_selected(&mut self) -> bool {
        let pos = self.selected.and_then(|s| self.rows.binary_search(&s).ok());
        self.scroll_to = pos;
        pos.is_some()
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, file: &LoadedFile, trace: &Trace) {
        egui::Panel::left("event_filter")
            .resizable(true)
            .default_size(230.0)
            .show(ui, |ui| {
                if self.filter_ui(ui, trace) {
                    self.rows = filter::filter_rows(&trace.events, &self.filter);
                }
            });
        egui::CentralPanel::default().show(ui, |ui| {
            ui.label(format!(
                "{} of {} events",
                self.rows.len(),
                self.counts.iter().sum::<u64>()
            ));
            self.table_ui(ui, file, trace);
        });
    }

    /// Returns whether the filter changed.
    fn filter_ui(&mut self, ui: &mut egui::Ui, trace: &Trace) -> bool {
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.strong("Events");
            if ui.button("All").clicked() {
                self.filter.names.fill(true);
                changed = true;
            }
            if ui.button("None").clicked() {
                self.filter.names.fill(false);
                changed = true;
            }
        });
        ui.separator();
        ui.label("Time range (ms)");
        ui.horizontal(|ui| {
            let from = ui.add(
                egui::TextEdit::singleline(&mut self.time_from)
                    .desired_width(70.0)
                    .hint_text("from"),
            );
            let to = ui.add(
                egui::TextEdit::singleline(&mut self.time_to)
                    .desired_width(70.0)
                    .hint_text("to"),
            );
            if from.changed() || to.changed() {
                match parse_range(&self.time_from, &self.time_to) {
                    Some(range) => {
                        self.range_valid = true;
                        self.filter.time_range = range;
                        changed = true;
                    }
                    None => self.range_valid = false,
                }
            }
        });
        if !self.range_valid {
            ui.colored_label(ui.visuals().error_fg_color, "not a number");
        }
        let path_text = |p: PathFilter| match p {
            PathFilter::Any => "any".to_owned(),
            PathFilter::NoPath => "none".to_owned(),
            PathFilter::Path(id) => id.to_string(),
        };
        // Only traces with path ids get a path filter (multipath-00 §4).
        if !self.paths.is_empty() {
            egui::ComboBox::from_label("path_id")
                .selected_text(path_text(self.filter.path))
                .show_ui(ui, |ui| {
                    let mut options = vec![PathFilter::Any, PathFilter::NoPath];
                    options.extend(self.paths.iter().map(|&p| PathFilter::Path(p)));
                    for opt in options {
                        changed |= ui
                            .selectable_value(&mut self.filter.path, opt, path_text(opt))
                            .changed();
                    }
                });
        }
        ui.separator();
        egui::ScrollArea::vertical().show(ui, |ui| {
            for (ns, ids) in &self.sections {
                if ids.is_empty() {
                    continue;
                }
                egui::CollapsingHeader::new(format!("{ns}:"))
                    .default_open(true)
                    .show(ui, |ui| {
                        for &i in ids {
                            let label = format!("{} ({})", trace.events.names[i], self.counts[i]);
                            changed |= ui.checkbox(&mut self.filter.names[i], label).changed();
                        }
                    });
            }
        });
        changed
    }

    fn table_ui(&mut self, ui: &mut egui::Ui, file: &LoadedFile, trace: &Trace) {
        let ix = &trace.events;
        let row_height = ui.spacing().interact_size.y;
        let with_group = self.filter.group.is_none();
        let mut table = TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::initial(90.0).at_least(60.0))
            .column(Column::initial(220.0).at_least(80.0));
        if with_group {
            table = table.column(Column::initial(120.0).at_least(60.0));
        }
        let mut table = table
            .column(Column::initial(60.0).at_least(40.0))
            .column(Column::remainder().at_least(100.0))
            .min_scrolled_height(0.0);
        if let Some(pos) = self.scroll_to.take() {
            table = table.scroll_to_row(pos, Some(egui::Align::Center));
        }
        let mut clicked = None;
        table
            .header(row_height, |mut header| {
                let titles = ["time (ms)", "name", "group", "path_id", "summary"];
                for title in titles.into_iter().filter(|&t| with_group || t != "group") {
                    header.col(|ui| {
                        ui.strong(title);
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, self.rows.len(), |mut row| {
                    let r = self.rows[row.index()] as usize;
                    row.set_selected(self.selected == Some(r as u32));
                    row.col(|ui| {
                        ui.label(format!("{:.3}", ix.time_ms[r] - self.start));
                    });
                    row.col(|ui| {
                        ui.add(egui::Label::new(ix.name(r)).truncate());
                    });
                    if with_group {
                        row.col(|ui| {
                            let name = group_name(trace, ix.group[r]);
                            ui.add(egui::Label::new(name).truncate());
                        });
                    }
                    row.col(|ui| {
                        if let Some(p) = ix.path_id(r) {
                            ui.label(p.to_string());
                        }
                    });
                    row.col(|ui| {
                        let summary = qlog_core::detail::summary(
                            trace.events.name(r),
                            file.event_bytes(trace, r),
                        );
                        ui.add(egui::Label::new(summary).truncate());
                    });
                    if row.response().clicked() {
                        clicked = Some(r as u32);
                    }
                });
            });
        if clicked.is_some() {
            self.selected = clicked;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_grouped_by_namespace() {
        assert_eq!(namespace_of("quic:packet_sent"), "quic");
        assert_eq!(namespace_of("http3:frame_created"), "http3");
        assert_eq!(namespace_of("http:x"), "http");
        assert_eq!(namespace_of("loglevel:info"), "loglevel");
        assert_eq!(namespace_of("simulation:marker"), "simulation");
        assert_eq!(namespace_of("pickle:lilly"), "other");
        assert_eq!(namespace_of("no_namespace"), "other");
    }

    #[test]
    fn time_range_fields() {
        assert_eq!(parse_range("", ""), Some(None));
        assert_eq!(parse_range(" 1.5 ", ""), Some(Some((1.5, f64::INFINITY))));
        assert_eq!(parse_range("", "20"), Some(Some((f64::NEG_INFINITY, 20.0))));
        assert_eq!(parse_range("x", "20"), None);
        assert_eq!(parse_range("inf", ""), None);
    }

    #[test]
    fn group_names() {
        let trace = Trace {
            groups: vec![String::new(), String::new(), "conn-a".into()],
            ..Default::default()
        };
        assert_eq!(group_name(&trace, 0), "(no group_id)");
        assert_eq!(group_name(&trace, 1), "(empty group_id)");
        assert_eq!(group_name(&trace, 2), "conn-a");
        assert_eq!(group_name(&trace, 3), "?");
    }
}
