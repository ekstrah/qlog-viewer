//! Event-list filtering (spec §6.2): a list of matching rows, built by scanning
//! the index columns.

use crate::index::EventIndex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PathFilter {
    #[default]
    Any,
    /// Events without a `path_id`.
    NoPath,
    Path(u32),
}

#[derive(Debug, Clone, PartialEq)]
pub struct EventFilter {
    /// The group shown (a trace's (trace, group) unit, spec §3.4).
    pub group: u32,
    /// Shown or hidden, per name id.
    pub names: Vec<bool>,
    /// Inclusive range in display ms (since the group's first event).
    pub time_range: Option<(f64, f64)>,
    pub path: PathFilter,
}

impl EventFilter {
    /// Shows every event of `group`.
    pub fn all(index: &EventIndex, group: u32) -> Self {
        EventFilter {
            group,
            names: vec![true; index.names.len()],
            time_range: None,
            path: PathFilter::Any,
        }
    }
}

/// The time of the group's first event: display times are relative to it
/// (spec §5.6). The index is sorted, so this is the first row of the group.
pub fn group_start(index: &EventIndex, group: u32) -> Option<f64> {
    index
        .group
        .iter()
        .position(|&g| g == group)
        .map(|row| index.time_ms[row])
}

/// Event count per name id, within one group.
pub fn name_counts(index: &EventIndex, group: u32) -> Vec<u64> {
    let mut counts = vec![0u64; index.names.len()];
    for (row, &g) in index.group.iter().enumerate() {
        if g == group {
            counts[index.name[row] as usize] += 1;
        }
    }
    counts
}

/// Event count per group id, for `groups` groups.
pub fn group_counts(index: &EventIndex, groups: usize) -> Vec<u64> {
    let mut counts = vec![0u64; groups];
    for &g in &index.group {
        counts[g as usize] += 1;
    }
    counts
}

/// The sorted, distinct `path_id` values in one group.
pub fn path_ids(index: &EventIndex, group: u32) -> Vec<u32> {
    let mut ids: Vec<u32> = (0..index.len())
        .filter(|&row| index.group[row] == group)
        .filter_map(|row| index.path_id(row))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Rows that pass the filter, in index (time) order.
pub fn filter_rows(index: &EventIndex, f: &EventFilter) -> Vec<u32> {
    let base = group_start(index, f.group).unwrap_or(0.0);
    (0..index.len())
        .filter(|&row| {
            index.group[row] == f.group
                && f.names
                    .get(index.name[row] as usize)
                    .copied()
                    .unwrap_or(true)
                && f.time_range.is_none_or(|(lo, hi)| {
                    let t = index.time_ms[row] - base;
                    lo <= t && t <= hi
                })
                && match f.path {
                    PathFilter::Any => true,
                    PathFilter::NoPath => index.path_id(row).is_none(),
                    PathFilter::Path(p) => index.path_id(row) == Some(p),
                }
        })
        .map(|row| row as u32)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows: (time, name id, group, path_id)
    fn index(rows: &[(f64, u16, u32, Option<u32>)]) -> EventIndex {
        let mut ix = EventIndex {
            names: vec!["quic:a".into(), "quic:b".into()],
            has_path_id: vec![0; rows.len().div_ceil(64)],
            ..Default::default()
        };
        for (row, &(t, n, g, p)) in rows.iter().enumerate() {
            ix.time_ms.push(t);
            ix.name.push(n);
            ix.group.push(g);
            ix.path_id.push(p.unwrap_or(0));
            if p.is_some() {
                ix.has_path_id[row / 64] |= 1 << (row % 64);
            }
            ix.offset.push(row as u64);
            ix.len.push(1);
        }
        ix
    }

    fn sample() -> EventIndex {
        index(&[
            (100.0, 0, 1, None),
            (101.0, 1, 1, Some(0)),
            (102.0, 0, 2, Some(1)),
            (105.0, 0, 1, Some(1)),
            (110.0, 1, 1, Some(0)),
        ])
    }

    #[test]
    fn all_shows_every_event_of_the_group() {
        let ix = sample();
        assert_eq!(
            filter_rows(&ix, &EventFilter::all(&ix, 1)),
            vec![0, 1, 3, 4]
        );
        assert_eq!(filter_rows(&ix, &EventFilter::all(&ix, 2)), vec![2]);
    }

    #[test]
    fn names_time_and_path_filters_combine() {
        let ix = sample();
        let mut f = EventFilter::all(&ix, 1);
        f.names[1] = false;
        assert_eq!(filter_rows(&ix, &f), vec![0, 3]);
        f.names[1] = true;
        f.time_range = Some((1.0, 5.0)); // display ms since 100.0
        assert_eq!(filter_rows(&ix, &f), vec![1, 3]);
        f.time_range = None;
        f.path = PathFilter::NoPath;
        assert_eq!(filter_rows(&ix, &f), vec![0]);
        f.path = PathFilter::Path(0);
        assert_eq!(filter_rows(&ix, &f), vec![1, 4]);
    }

    #[test]
    fn counts_paths_and_group_start() {
        let ix = sample();
        assert_eq!(name_counts(&ix, 1), vec![2, 2]);
        assert_eq!(path_ids(&ix, 1), vec![0, 1]);
        assert_eq!(group_start(&ix, 2), Some(102.0));
        assert_eq!(group_start(&ix, 9), None);
        assert_eq!(group_counts(&ix, 3), vec![0, 4, 1]);
    }
}
