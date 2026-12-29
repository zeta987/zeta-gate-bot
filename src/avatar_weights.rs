//! A within-chat likelihood ratio for review ordering only. The database provides
//! one current vote per account and omits revoked observations.

use crate::avatar_model::Style;
use crate::db::avatar_styles::{Label, Vote};

pub(crate) use crate::bot::texts::avatar_hint as hint;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Weight {
    pub points: i16,
    pub removed: usize,
    pub removed_total: usize,
    pub released: usize,
    pub released_total: usize,
    pub regular: usize,
    pub regular_total: usize,
}

fn share(matches: usize, total: usize) -> f64 {
    (matches as f64 + 0.5) / (total as f64 + 1.0)
}

impl Weight {
    fn points(self) -> i16 {
        let controls = self.released + self.regular;
        let total = self.released_total + self.regular_total;
        if self.removed_total < 5 || total < 5 {
            return 0;
        }

        let removed = share(self.removed, self.removed_total);
        let control = share(controls, total);
        // Allow either side to change one classification against the observed
        // direction. This also covers dropping any one vote from either sample.
        if (removed - control).abs() <= 1.0 / (self.removed_total.min(total) as f64 + 1.0) + f64::EPSILON {
            return 0;
        }

        // Do not let a large pool of regulars drown out explicit releases (or
        // vice versa) when the smaller sample independently points the other way.
        for (hits, count) in [(self.released, self.released_total), (self.regular, self.regular_total)] {
            let delta = removed - share(hits, count);
            if count >= 2
                && delta * (removed - control) < 0.0
                && delta.abs() > 1.0 / (count as f64 + 1.0) + f64::EPSILON
            {
                return 0;
            }
        }
        (100.0 * (removed / control).ln()).round().clamp(-100.0, 100.0) as i16
    }
}

/// Exclude the subject even when their previous label or style differs.
/// A target of zero is reserved for the aggregate admin report.
pub(crate) fn weight(votes: &[Vote], target: i64, style: Style) -> Option<Weight> {
    let mut w = Weight::default();
    for vote in votes.iter().filter(|vote| vote.user != target) {
        let (hits, total) = match vote.label {
            Label::Removed => (&mut w.removed, &mut w.removed_total),
            Label::Released => (&mut w.released, &mut w.released_total),
            Label::Regular => (&mut w.regular, &mut w.regular_total),
        };
        *hits += usize::from(vote.style == style);
        *total += 1;
    }
    if w.removed_total + w.released_total + w.regular_total == 0 {
        return None;
    }
    w.points = w.points();
    Some(w)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Style::{Anime, Real};

    fn votes(removed: [usize; 2], released: [usize; 2], regular: [usize; 2]) -> Vec<Vote> {
        let mut votes = Vec::new();
        for (label, counts) in [
            (Label::Removed, removed),
            (Label::Released, released),
            (Label::Regular, regular),
        ] {
            for (style, count) in [Anime, Real].into_iter().zip(counts) {
                for _ in 0..count {
                    votes.push(Vote {
                        user: votes.len() as i64 + 1,
                        label,
                        style,
                    });
                }
            }
        }
        votes
    }

    #[test]
    fn either_style_can_raise_or_lower_priority() {
        let a = votes([7, 3], [1, 4], [2, 3]);
        let b = votes([3, 7], [4, 1], [3, 2]);
        for (data, higher, lower) in [(&a, Anime, Real), (&b, Real, Anime)] {
            let w = weight(data, 0, higher).unwrap();
            assert_eq!((w.points, w.removed, w.released, w.regular), (76, 7, 1, 2));
            assert_eq!(weight(data, 0, lower).unwrap().points, -76);
        }
        let extreme = votes([12, 0], [0, 0], [0, 12]);
        assert_eq!(weight(&extreme, 0, Anime).unwrap().points, 100);
        assert_eq!(weight(&extreme, 0, Real).unwrap().points, -100);
    }

    #[test]
    fn previous_label_and_reversal_never_affect_the_subject() {
        let mut data = votes([5, 0], [0, 5], [0, 0]);
        let before = weight(&data, 1, Real).unwrap();
        assert_eq!((before.points, before.removed_total), (0, 4));
        assert!(weight(&data, 0, Real).unwrap().points < 0);
        data.remove(0);
        assert_eq!(weight(&data, 0, Real), Some(before));
        data.push(Vote {
            user: 1,
            label: Label::Released,
            style: Anime,
        });
        assert_eq!(weight(&data, 1, Real), Some(before));
        let after = weight(&data, 0, Real).unwrap();
        assert_eq!((after.points, after.removed_total, after.released_total), (0, 4, 6));
        assert_eq!(weight(&data[..1], 2, Anime), None);
    }

    #[test]
    fn sparse_uninformative_and_contradictory_samples_are_neutral() {
        assert_eq!(weight(&[], 0, Anime), None);
        for data in [
            votes([0, 0], [4, 2], [0, 0]),
            votes([5, 5], [0, 0], [0, 0]),
            votes([5, 0], [0, 4], [0, 0]),
            votes([100, 0], [5, 0], [0, 0]),
            votes([6, 4], [5, 5], [0, 0]),
            votes([5, 5], [2, 3], [0, 0]),
            votes([5, 5], [3, 0], [0, 30]),
            votes([5, 5], [5, 0], [0, 30]),
            votes([5, 5], [0, 30], [5, 0]),
        ] {
            for style in [Anime, Real] {
                assert_eq!(weight(&data, 0, style).unwrap().points, 0);
            }
        }
    }
}
