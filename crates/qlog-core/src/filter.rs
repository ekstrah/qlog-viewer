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
    /// The group shown (spec §3.4), or `None` for all groups of the trace.
    pub group: Option<u32>,
    /// Shown or hidden, per name id.
    pub names: Vec<bool>,
    /// Inclusive range in display ms (since the first event shown).
    pub time_range: Option<(f64, f64)>,
    pub path: PathFilter,
}

impl EventFilter {
    /// Shows every event of `group` (or of all groups).
    pub fn all(index: &EventIndex, group: Option<u32>) -> Self {
        EventFilter {
            group,
            names: vec![true; index.names.len()],
            time_range: None,
            path: PathFilter::Any,
        }
    }
}

/// Whether a row of group `g` belongs to the shown group (`None` is all groups).
fn in_group(g: u32, group: Option<u32>) -> bool {
    group.is_none_or(|want| want == g)
}

/// The time of the first event shown (the group's, or the trace's for all
/// groups): display times are relative to it (spec §5.6). The index is
/// sorted, so this is the first matching row.
pub fn group_start(index: &EventIndex, group: Option<u32>) -> Option<f64> {
    index
        .group
        .iter()
        .position(|&g| in_group(g, group))
        .and_then(|row| index.time_ms.get(row).copied())
}

/// Event count per name id, within the group (or all groups).
pub fn name_counts(index: &EventIndex, group: Option<u32>) -> Vec<u64> {
    let mut counts = vec![0u64; index.names.len()];
    for (row, &g) in index.group.iter().enumerate() {
        if in_group(g, group) {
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

/// The sorted, distinct `path_id` values in the group (or all groups).
pub fn path_ids(index: &EventIndex, group: Option<u32>) -> Vec<u32> {
    let mut ids: Vec<u32> = (0..index.len())
        .filter(|&row| in_group(index.group[row], group))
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
            in_group(index.group[row], f.group)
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
            filter_rows(&ix, &EventFilter::all(&ix, Some(1))),
            vec![0, 1, 3, 4]
        );
        assert_eq!(filter_rows(&ix, &EventFilter::all(&ix, Some(2))), vec![2]);
    }

    #[test]
    fn names_time_and_path_filters_combine() {
        let ix = sample();
        let mut f = EventFilter::all(&ix, Some(1));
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
        assert_eq!(name_counts(&ix, Some(1)), vec![2, 2]);
        assert_eq!(path_ids(&ix, Some(1)), vec![0, 1]);
        assert_eq!(group_start(&ix, Some(2)), Some(102.0));
        assert_eq!(group_start(&ix, Some(9)), None);
        assert_eq!(group_counts(&ix, 3), vec![0, 4, 1]);
    }

    #[test]
    fn all_groups_shows_every_event_of_the_trace() {
        let ix = sample();
        assert_eq!(
            filter_rows(&ix, &EventFilter::all(&ix, None)),
            vec![0, 1, 2, 3, 4]
        );
        assert_eq!(name_counts(&ix, None), vec![3, 2]);
        assert_eq!(path_ids(&ix, None), vec![0, 1]);
        assert_eq!(group_start(&ix, None), Some(100.0));
        let mut f = EventFilter::all(&ix, None);
        f.time_range = Some((2.0, 5.0)); // display ms since the trace's first event (100.0)
        assert_eq!(filter_rows(&ix, &f), vec![2, 3]);
        f.time_range = None;
        f.path = PathFilter::Path(1);
        assert_eq!(filter_rows(&ix, &f), vec![2, 3]);
        assert_eq!(group_start(&EventIndex::default(), None), None);
    }
}
