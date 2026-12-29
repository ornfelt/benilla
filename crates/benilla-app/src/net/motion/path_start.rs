//! Where a monster move's path starts and how long it runs, as `SMSG_MONSTER_MOVE`'s handler
//! `0x6018f0` settles both before it installs the path (`0x601fe7`): from where the unit stands,
//! not the packet's start, and no faster than a multiple of the unit's run speed.

/// `[0x80c450]`, (1/36 yd)²: two points this near are one.
const SAME_POINT_SQ: f64 = 1.0 / 1296.0;
/// `[0x803568]`: a path of this length or less is not walked (`0x601f31`).
const SHORTEST_PATH: f32 = 1.0 / 6.0;

/// A path for a unit standing at `at`. `sent` is the packet's, its start first; empty when nothing
/// of it is left to walk.
///
/// A ground path goes through `0x6021c0`. The unit's place is judged per leg, by which side of the
/// leg's two end planes it stands on:
/// - before every leg: its position goes in front, unless it is within 1 yd of the first point on
///   the level (`0x602324`-`0x602362`);
/// - past every leg: one leg to the last point (`0x6023c5`), or nothing within 1/36 yd of it;
/// - between a leg's ends: the points behind go, and the path starts at the unit's foot on that
///   leg, or at the unit when the foot is within 1/36 yd of the leg's end (`0x60251c`-`0x6025c0`);
/// - past one leg and before the next, on the outside of a corner: the points behind go, and the
///   unit is placed as before every leg (`0x6025cd`-`0x602619`).
///
/// A flying path never uses the packet's start: it runs from the unit through the points after it,
/// the first of them dropped within 1/36 yd of the unit (`0x601b7e`-`0x601c66`).
pub(in crate::net) fn from_where_it_stands(
    mut sent: Vec<[f32; 3]>,
    at: [f32; 3],
    flying: bool,
) -> Vec<[f32; 3]> {
    if flying {
        if sent.is_empty() {
            return sent;
        }
        sent[0] = at;
        if sent.len() > 1 && dist_sq(sent[1], at) < SAME_POINT_SQ {
            sent.remove(1);
        }
        return sent;
    }
    // One point after the start, the start itself: the parser keeps one (`0x601d41`-`0x601d79`).
    if sent.len() == 2 && dist_sq(sent[1], sent[0]) <= SAME_POINT_SQ {
        sent.pop();
    }
    let Some(&last) = sent.last() else {
        return sent;
    };
    if sent.len() == 1 {
        if dist_sq(last, at) < SAME_POINT_SQ {
            return Vec::new();
        }
        return vec![at, last];
    }
    // The unit against a leg's end planes: how far each end lies ahead of it along the leg.
    let ends = |leg: &[[f32; 3]]| {
        let along = sub(leg[1], leg[0]);
        (dot(along, sub(leg[0], at)), dot(along, sub(leg[1], at)))
    };
    let in_front = |mut path: Vec<[f32; 3]>| {
        let d = sub(path[0], at);
        if d[0] * d[0] + d[1] * d[1] >= 1.0 {
            path.insert(0, at);
        }
        path
    };
    if sent.windows(2).all(|leg| {
        let (from, to) = ends(leg);
        from >= 0.0 && to >= 0.0
    }) {
        return in_front(sent);
    }
    if sent.windows(2).all(|leg| {
        let (from, to) = ends(leg);
        from <= 0.0 && to <= 0.0
    }) {
        if dist_sq(last, at) < SAME_POINT_SQ {
            return Vec::new();
        }
        return vec![at, last];
    }
    for i in 0..sent.len() - 1 {
        if sent[i] == sent[i + 1] {
            continue; // no direction: `0x60244b` divides by its length, and NaN takes neither branch
        }
        let (from, to) = ends(&sent[i..]);
        if from <= 0.0 && to >= 0.0 {
            let t = from / (from - to);
            let foot = std::array::from_fn(|a| {
                (f64::from(sent[i][a]) + (f64::from(sent[i + 1][a]) - f64::from(sent[i][a])) * t)
                    as f32
            });
            sent.drain(..i);
            sent[0] = if dist_sq(sent[1], foot) < SAME_POINT_SQ {
                at
            } else {
                foot
            };
            return sent;
        }
        if from >= 0.0 && to >= 0.0 {
            sent.drain(..i);
            return in_front(sent);
        }
    }
    sent
}

/// The milliseconds `path` runs for (`0x601eda`-`0x601fcc`): its length at the speed the sent
/// duration gives it, capped at 4× the unit's `run` speed (`[0x80306c]`), 10× for a flying one
/// (`[0x801624]`); a sent 0 runs at the cap. `None` for a path that is not walked: 1/6 yd or less,
/// or a speed of 2^-20 or less (`[0x8026bc]`).
pub(in crate::net) fn duration_ms(
    path: &[[f32; 3]],
    sent_ms: u32,
    run: f32,
    flying: bool,
) -> Option<u32> {
    let length: f64 = path.windows(2).map(|w| dist_sq(w[1], w[0]).sqrt()).sum();
    if length.is_nan() || length <= f64::from(SHORTEST_PATH) {
        return None;
    }
    let cap = f64::from(run) * if flying { 10.0 } else { 4.0 };
    let speed = if sent_ms == 0 {
        cap
    } else {
        // Stored as a float (`0x601f7b`).
        let sent = f64::from((length / (f64::from(sent_ms) * f64::from(0.001f32))) as f32);
        if sent < cap {
            sent
        } else {
            cap
        }
    };
    if speed.is_nan() || speed <= f64::from(2.0f32.powi(-20)) {
        return None;
    }
    // Stored as a float before the integer store (`0x601fac`-`0x601fb2`).
    let ms = ((length / speed * 1000.0) as f32).round_ties_even();
    Some(if ms <= 1.0 { 1 } else { ms as u32 })
}

/// A monster move's stop (type 1) 3 yd or more from where its unit stands, as the path the
/// reference runs it as: the squared distance against `[0x80c5bc]` = 9.0 (`0x6019be`), then one
/// leg from the unit to the stop point (`0x601aca`-`0x601b68`), sent as no duration, so at the cap
/// ([`duration_ms`]). `None` for a nearer stop, which leaves the unit where it stands (`0x6019df`
/// → `0x618750`).
pub(in crate::net) fn far_stop(
    from: [f32; 3],
    to: [f32; 3],
    run: f32,
) -> Option<(Vec<[f32; 3]>, u32)> {
    let squared = dist_sq(to, from);
    if squared.is_nan() || squared < 9.0 {
        return None; // NaN included: `0x6019ca` reads it as near
    }
    let leg = vec![from, to];
    let ms = duration_ms(&leg, 0, run, false)?;
    Some((leg, ms))
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f64; 3] {
    std::array::from_fn(|i| f64::from(a[i]) - f64::from(b[i]))
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn dist_sq(a: [f32; 3], b: [f32; 3]) -> f64 {
    let d = sub(a, b);
    dot(d, d)
}

#[cfg(test)]
mod tests {
    use super::{duration_ms, from_where_it_stands};

    /// East 10 yd, then north 10 yd.
    fn corner() -> Vec<[f32; 3]> {
        vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [10.0, 10.0, 0.0]]
    }

    #[test]
    fn a_ground_path_starts_where_the_unit_stands() {
        let [a, b, c] = [[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [10.0, 10.0, 0.0]];
        for (at, want, why) in [
            (
                [-5.0, -1.0, 0.0],
                vec![[-5.0, -1.0, 0.0], a, b, c],
                "behind the start",
            ),
            (
                [-0.5, -0.5, 0.0],
                vec![a, b, c],
                "under a yard short: as sent",
            ),
            (
                [4.0, 0.0, 0.0],
                vec![[4.0, 0.0, 0.0], b, c],
                "on the first leg",
            ),
            (
                [4.0, -1.0, 0.0],
                vec![[4.0, 0.0, 0.0], b, c],
                "beside it: its foot on the leg",
            ),
            (
                [9.99, -1.0, 0.0],
                vec![[9.99, -1.0, 0.0], b, c],
                "level with its end: the unit",
            ),
            (
                [13.0, 4.0, 0.0],
                vec![[10.0, 4.0, 0.0], c],
                "beside the second",
            ),
            (
                [13.0, -4.0, 0.0],
                vec![[13.0, -4.0, 0.0], b, c],
                "outside the corner",
            ),
            (
                [10.5, -0.5, 0.0],
                vec![b, c],
                "outside it, under a yard off",
            ),
            (
                [12.0, 13.0, 0.0],
                vec![[12.0, 13.0, 0.0], c],
                "past the end: back to it",
            ),
            ([10.01, 10.01, 0.0], vec![], "at the end"),
        ] {
            assert_eq!(from_where_it_stands(corner(), at, false), want, "{why}");
        }
    }

    #[test]
    fn a_path_of_one_point_runs_there_from_the_unit() {
        let hop = vec![[3.0, 0.0, 0.0], [3.0, 0.0, 0.0]];
        assert_eq!(
            from_where_it_stands(hop.clone(), [0.0; 3], false),
            [[0.0; 3], [3.0, 0.0, 0.0]]
        );
        assert!(from_where_it_stands(hop, [3.0, 0.01, 0.0], false).is_empty());
        assert!(from_where_it_stands(vec![], [0.0; 3], false).is_empty());
    }

    /// A flying path is never cut: it runs from the unit through every point after the start.
    #[test]
    fn a_flying_path_starts_at_the_unit_whatever_was_sent() {
        let at = [4.0, -1.0, 7.0];
        assert_eq!(
            from_where_it_stands(corner(), at, true),
            [at, [10.0, 0.0, 0.0], [10.0, 10.0, 0.0]]
        );
        let at = [10.0, 0.01, 0.0];
        assert_eq!(
            from_where_it_stands(corner(), at, true),
            [at, [10.0, 10.0, 0.0]]
        );
    }

    #[test]
    fn a_path_runs_at_its_sent_speed_up_to_a_multiple_of_the_run_speed() {
        let leg = [[0.0, 0.0, 0.0], [28.0, 0.0, 0.0]];
        for (sent, flying, want, why) in [
            (4000, false, Some(4000), "7 yd/s: as sent"),
            (500, false, Some(1000), "56 yd/s: held to 4 × 7"),
            (500, true, Some(500), "flying: under 10 × 7"),
            (100, true, Some(400), "flying: held to 10 × 7"),
            (0, false, Some(1000), "no duration: the cap"),
        ] {
            assert_eq!(duration_ms(&leg, sent, 7.0, flying), want, "{why}");
        }
        let step = [[0.0, 0.0, 0.0], [0.16, 0.0, 0.0]];
        assert_eq!(duration_ms(&step, 1000, 7.0, false), None, "1/6 yd or less");
        assert_eq!(duration_ms(&leg, 0, 0.0, false), None, "no speed");
        assert_eq!(duration_ms(&[], 1000, 7.0, false), None);
    }
}
