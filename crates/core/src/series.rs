//! Series (e.g. 5 or 10 shots) and group statistics for the session
//! overview: totals, ring totals, mean point of impact and group size.

use crate::session::Session;
use crate::target::TargetSpec;

/// Index (0-based) of the series that shot index `i` (0-based) belongs to.
/// A `size` of 0 means "no series": everything is series 0.
pub fn series_of(i: usize, size: usize) -> usize {
    i.checked_div(size).unwrap_or(0)
}

/// Range of shot indices in series `series` of a session with `count` shots.
pub fn series_range(series: usize, size: usize, count: usize) -> std::ops::Range<usize> {
    if size == 0 {
        return 0..count;
    }
    let start = (series * size).min(count);
    start..((series + 1) * size).min(count)
}

/// Statistics over a group of shots, computed with the session's calibration.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GroupStats {
    /// Shots in the group, with or without a position.
    pub shots: usize,
    /// Shots with a position (scored).
    pub scored: usize,
    /// Sum of decimal scores.
    pub total: f64,
    /// Sum of whole rings (decimal score truncated).
    pub ring_total: u32,
    /// Best and worst shot as (shot number, decimal score).
    pub best: Option<(usize, f64)>,
    pub worst: Option<(usize, f64)>,
    /// Mean point of impact (mm, x right, y up).
    pub centre: Option<[f64; 2]>,
    /// Largest centre-to-centre distance between two shots (mm).
    pub extreme_spread: f64,
    /// Mean distance of the shots from their own centre (mm).
    pub mean_radius: f64,
}

impl GroupStats {
    /// Mean decimal score of the scored shots.
    pub fn average(&self) -> Option<f64> {
        (self.scored > 0).then(|| self.total / self.scored as f64)
    }
}

/// Statistics for the shots with indices in `range`.
pub fn group_stats(session: &Session, range: std::ops::Range<usize>) -> GroupStats {
    let shots = &session.shots()[range];
    let scored: Vec<(usize, f64, [f64; 2])> =
        shots.iter().filter_map(|s| session.metrics(s).map(|m| (s.number, m.score, m.pos))).collect();
    let mut g = GroupStats { shots: shots.len(), scored: scored.len(), ..Default::default() };
    if scored.is_empty() {
        return g;
    }
    // Sum in tenths so 10.9 + 10.2 is exactly 21.1.
    let tenths: i64 = scored.iter().map(|s| (s.1 * 10.0).round() as i64).sum();
    g.total = tenths as f64 / 10.0;
    g.ring_total = scored.iter().map(|s| s.1.floor() as u32).sum();
    g.best = scored.iter().map(|s| (s.0, s.1)).fold(None, |b, s| if b.is_none_or(|b: (usize, f64)| s.1 > b.1) { Some(s) } else { b });
    g.worst = scored.iter().map(|s| (s.0, s.1)).fold(None, |w, s| if w.is_none_or(|w: (usize, f64)| s.1 < w.1) { Some(s) } else { w });
    let n = scored.len() as f64;
    let c = scored.iter().fold([0.0, 0.0], |a, s| [a[0] + s.2[0] / n, a[1] + s.2[1] / n]);
    g.centre = Some(c);
    g.mean_radius = scored.iter().map(|s| (s.2[0] - c[0]).hypot(s.2[1] - c[1])).sum::<f64>() / n;
    for (i, a) in scored.iter().enumerate() {
        for b in &scored[i + 1..] {
            g.extreme_spread = g.extreme_spread.max((a.2[0] - b.2[0]).hypot(a.2[1] - b.2[1]));
        }
    }
    g
}

/// Statistics per series of `size` shots (the last one may be incomplete).
pub fn series_stats(session: &Session, size: usize) -> Vec<GroupStats> {
    let count = session.shots().len();
    if count == 0 {
        return Vec::new();
    }
    let n = series_of(count - 1, size) + 1;
    (0..n).map(|k| group_stats(session, series_range(k, size, count))).collect()
}

/// Largest distance (mm) of the group centre from the target centre for
/// which a calibration check counts as passed: a quarter ring.
pub fn zero_tolerance(spec: &TargetSpec) -> f64 {
    spec.ring_step / 4.0
}

/// Describes a mean point of impact as e.g. "1.2 mm right, 0.4 mm low".
pub fn describe_offset(c: [f64; 2]) -> String {
    let h = if c[0] >= 0.0 { "right" } else { "left" };
    let v = if c[1] >= 0.0 { "high" } else { "low" };
    format!("{:.1} mm {h}, {:.1} mm {v}", c[0].abs(), c[1].abs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{SessionConfig, Shot};

    fn session(positions: &[Option<[f64; 2]>]) -> Session {
        let shots = positions
            .iter()
            .enumerate()
            .map(|(i, p)| Shot { number: i + 1, t: i as f64, raw_pos: *p, trace: Vec::new() })
            .collect();
        Session::from_shots(TargetSpec::AIR_RIFLE_10M, SessionConfig::default(), [0.0, 0.0], shots)
    }

    #[test]
    fn series_indices() {
        assert_eq!(series_of(0, 5), 0);
        assert_eq!(series_of(4, 5), 0);
        assert_eq!(series_of(5, 5), 1);
        assert_eq!(series_of(7, 0), 0);
        assert_eq!(series_range(1, 5, 7), 5..7);
        assert_eq!(series_range(0, 0, 7), 0..7);
        assert_eq!(series_range(3, 5, 7), 7..7);
    }

    #[test]
    fn group_totals_and_spread() {
        // Centre shot (10.9), and shots 2.5 mm right / left.
        let s = session(&[Some([0.0, 0.0]), Some([2.5, 0.0]), Some([-2.5, 0.0]), None]);
        let g = group_stats(&s, 0..4);
        assert_eq!(g.shots, 4);
        assert_eq!(g.scored, 3);
        let right = TargetSpec::AIR_RIFLE_10M.score([2.5, 0.0]);
        assert_eq!(g.total, ((10.9 + 2.0 * right) * 10.0_f64).round() / 10.0);
        assert_eq!(g.ring_total, 10 + 2 * right.floor() as u32);
        assert_eq!(g.best, Some((1, 10.9)));
        assert_eq!(g.worst.map(|w| w.1), Some(right));
        assert_eq!(g.centre, Some([0.0, 0.0]));
        assert!((g.extreme_spread - 5.0).abs() < 1e-9);
        assert!((g.mean_radius - 5.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn series_split_with_incomplete_last() {
        let s = session(&[Some([0.0, 0.0]); 7]);
        let st = series_stats(&s, 5);
        assert_eq!(st.len(), 2);
        assert_eq!(st[0].shots, 5);
        assert_eq!(st[0].total, 54.5);
        assert_eq!(st[0].ring_total, 50);
        assert_eq!(st[1].shots, 2);
        assert_eq!(series_stats(&s, 0).len(), 1);
        assert!(series_stats(&session(&[]), 5).is_empty());
    }

    #[test]
    fn check_tolerance_is_a_quarter_ring() {
        assert_eq!(zero_tolerance(&TargetSpec::AIR_RIFLE_10M), 0.625);
        assert_eq!(zero_tolerance(&TargetSpec::AIR_PISTOL_10M), 2.0);
    }

    #[test]
    fn offset_text() {
        assert_eq!(describe_offset([1.25, -0.4]), "1.2 mm right, 0.4 mm low");
        assert_eq!(describe_offset([-2.0, 3.0]), "2.0 mm left, 3.0 mm high");
    }
}
