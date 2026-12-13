//! Level of detail for time series and markers (spec §7): a min/max pyramid
//! per series, so drawing cost follows screen pixels, not trace size.

/// A series of points sorted by x, each from one event row, with its pyramid.
///
/// Level `k` (1-based) holds the min and max y of each block of `2^k` points;
/// `levels[k - 1]` is level `k`. Together the levels hold about as many
/// values as the series has points: about 2× the y data, as spec §7 says.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Series {
    /// `[x, y]`, sorted by x.
    pub pts: Vec<[f64; 2]>,
    /// The event row of each point (an index row of the trace).
    pub rows: Vec<u32>,
    levels: Vec<Vec<[f64; 2]>>,
}

impl Series {
    /// Builds the pyramid. `pts` must be sorted by x and have one row each.
    pub fn new(pts: Vec<[f64; 2]>, rows: Vec<u32>) -> Series {
        debug_assert_eq!(pts.len(), rows.len());
        debug_assert!(pts.windows(2).all(|w| w[0][0] <= w[1][0]));
        let mut levels = Vec::new();
        if pts.len() > 1 {
            let ys: Vec<[f64; 2]> = pts.iter().map(|p| [p[1], p[1]]).collect();
            levels.push(merge_pairs(&ys));
        }
        while let Some(last) = levels.last().filter(|l| l.len() > 1) {
            let next = merge_pairs(last);
            levels.push(next);
        }
        Series { pts, rows, levels }
    }

    pub fn len(&self) -> usize {
        self.pts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pts.is_empty()
    }

    /// The smallest and largest y, from the pyramid's top level.
    pub fn y_range(&self) -> Option<[f64; 2]> {
        match self.levels.last() {
            Some(top) => top.first().copied(),
            None => self.pts.first().map(|p| [p[1], p[1]]),
        }
    }

    /// The index range to draw for x in `lo..=hi`: the points inside, plus one
    /// on each side so lines run to the plot's edges.
    fn span(&self, lo: f64, hi: f64) -> (usize, usize) {
        let i0 = self.pts.partition_point(|p| p[0] < lo).saturating_sub(1);
        let i1 = (self.pts.partition_point(|p| p[0] <= hi) + 1).min(self.pts.len());
        (i0, i1.max(i0))
    }

    /// The points to draw for x in `lo..=hi`, at most `max_points` of them
    /// when decimated. If the raw points fit, they are returned as they are.
    /// Otherwise each block of the coarsest level that fits gives two points
    /// at the block's first x: its min and its max. Spikes survive (spec §7).
    pub fn visible(&self, lo: f64, hi: f64, max_points: usize) -> Vec<[f64; 2]> {
        let (i0, i1) = self.span(lo, hi);
        if i1 - i0 <= max_points.max(2) {
            return self.pts[i0..i1].to_vec();
        }
        let max_blocks = (max_points / 2).max(1);
        let mut k = 1;
        while k < self.levels.len() && blocks(i0, i1, k) > max_blocks {
            k += 1;
        }
        let level = &self.levels[k - 1];
        let mut out = Vec::with_capacity(2 * blocks(i0, i1, k));
        for b in (i0 >> k)..i1.div_ceil(1 << k) {
            let x = self.pts[b << k][0];
            let [min, max] = level[b];
            out.push([x, min]);
            out.push([x, max]);
        }
        out
    }

    /// The raw point nearest to the pointer among those with x in `lo..=hi`,
    /// by `dist` (screen distance, say). When markers are decimated this
    /// finds the raw event in the clicked block (spec §6.3).
    pub fn nearest(&self, lo: f64, hi: f64, dist: impl Fn([f64; 2]) -> f64) -> Option<usize> {
        let start = self.pts.partition_point(|p| p[0] < lo);
        let end = self.pts.partition_point(|p| p[0] <= hi);
        (start..end.max(start))
            .map(|i| (i, dist(self.pts[i])))
            .filter(|(_, d)| d.is_finite())
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
    }

    /// Heap bytes held, for the scale test.
    pub fn heap_bytes(&self) -> usize {
        use std::mem::size_of;
        self.pts.capacity() * size_of::<[f64; 2]>()
            + self.rows.capacity() * size_of::<u32>()
            + self
                .levels
                .iter()
                .map(|l| l.capacity() * size_of::<[f64; 2]>())
                .sum::<usize>()
    }
}

/// The next pyramid level: each pair of `[min, max]` blocks merged into one.
fn merge_pairs(level: &[[f64; 2]]) -> Vec<[f64; 2]> {
    level
        .chunks(2)
        .map(|c| match c {
            [a, b] => [a[0].min(b[0]), a[1].max(b[1])],
            [a] => *a,
            _ => unreachable!("chunks(2) yields one or two blocks"),
        })
        .collect()
}

/// How many level-`k` blocks cover indices `i0..i1`.
fn blocks(i0: usize, i1: usize, k: usize) -> usize {
    i1.div_ceil(1 << k) - (i0 >> k)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic pseudo-random series (a 64-bit LCG), x strictly rising.
    fn series(n: usize, seed: u64) -> Series {
        let mut s = seed;
        let mut next = || {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (s >> 33) as f64 / (1u64 << 31) as f64
        };
        let pts: Vec<[f64; 2]> = (0..n).map(|i| [i as f64 * 0.5, next() * 1000.0]).collect();
        let rows = (0..n as u32).collect();
        Series::new(pts, rows)
    }

    #[test]
    fn small_ranges_are_returned_raw_with_one_point_beyond_each_edge() {
        let s = series(100, 1);
        let v = s.visible(10.0, 20.0, 1000);
        // x = 10.0 is index 20, x = 20.0 is index 40; plus 19 and 41.
        assert_eq!(v, s.pts[19..42].to_vec());
        assert_eq!(s.visible(-5.0, 1e9, 1000), s.pts);
        assert!(Series::new(vec![], vec![]).visible(0.0, 1.0, 10).is_empty());
    }

    #[test]
    fn decimation_matches_brute_force_min_max() {
        for (n, seed) in [(1000, 7), (1023, 8), (4097, 9), (100_000, 10)] {
            let s = series(n, seed);
            let last_x = s.pts[n - 1][0];
            for (lo, hi, max_points) in [
                (0.0, last_x, 64),
                (0.0, last_x, 500),
                (last_x * 0.1, last_x * 0.7, 100),
                (last_x * 0.33, last_x * 0.34, 8),
            ] {
                let v = s.visible(lo, hi, max_points);
                let (i0, i1) = s.span(lo, hi);
                if i1 - i0 <= max_points {
                    assert_eq!(v, s.pts[i0..i1].to_vec());
                    continue;
                }
                assert!(v.len() <= max_points, "n={n} len={}", v.len());
                // x = index / 2, so the x step between blocks gives the block size.
                let k = (((v[2][0] - v[0][0]) * 2.0) as usize).trailing_zeros() as usize;
                for (j, pair) in v.chunks(2).enumerate() {
                    let b = (i0 >> k) + j;
                    let block = &s.pts[(b << k)..((b + 1) << k).min(n)];
                    let min = block.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min);
                    let max = block.iter().map(|p| p[1]).fold(f64::NEG_INFINITY, f64::max);
                    assert_eq!(
                        pair,
                        [[block[0][0], min], [block[0][0], max]],
                        "n={n} b={b}"
                    );
                }
            }
        }
    }

    #[test]
    fn spikes_survive_decimation() {
        let mut pts: Vec<[f64; 2]> = (0..10_000).map(|i| [i as f64, 50.0]).collect();
        pts[6_789][1] = 0.0; // a cwnd collapse
        pts[1_234][1] = 900.0;
        let s = Series::new(pts, (0..10_000).collect());
        let v = s.visible(0.0, 10_000.0, 40);
        assert!(v.len() <= 40);
        assert!(v.iter().any(|p| p[1] == 0.0));
        assert!(v.iter().any(|p| p[1] == 900.0));
    }

    #[test]
    fn nearest_picks_the_raw_point_closest_to_the_pointer() {
        let s = Series::new(
            vec![[0.0, 0.0], [1.0, 10.0], [2.0, 0.0], [3.0, 5.0]],
            vec![7, 8, 9, 10],
        );
        let at = |px: f64, py: f64| move |p: [f64; 2]| (p[0] - px).hypot(p[1] - py);
        assert_eq!(s.nearest(0.0, 3.0, at(1.9, 0.5)), Some(2));
        assert_eq!(s.nearest(0.0, 3.0, at(1.2, 9.0)), Some(1));
        // Only points with x in the window count.
        assert_eq!(s.nearest(2.5, 3.0, at(1.0, 10.0)), Some(3));
        assert_eq!(s.nearest(3.5, 9.0, at(1.0, 10.0)), None);
        assert_eq!(s.rows[s.nearest(0.0, 3.0, at(0.0, 0.0)).unwrap()], 7);
    }

    #[test]
    fn pyramid_memory_is_about_the_size_of_the_series() {
        let s = series(1 << 16, 3);
        let level_values: usize = s.levels.iter().map(Vec::len).sum();
        // n/2 + n/4 + ... + 1 = n - 1 blocks.
        assert_eq!(level_values, (1 << 16) - 1);
    }

    #[test]
    fn y_range_covers_every_point() {
        for n in [1, 2, 3, 1000] {
            let s = series(n, 11);
            let min = s.pts.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min);
            let max = s.pts.iter().map(|p| p[1]).fold(f64::NEG_INFINITY, f64::max);
            assert_eq!(s.y_range(), Some([min, max]), "n={n}");
        }
        assert_eq!(Series::default().y_range(), None);
    }
}
