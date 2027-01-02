//! osu!stable slider curve trimming and timing calculation, ported from
//! `danser-go`'s `NewMultiCurveT` and `Slider.calculateFollowPointsStable`.
//!
//! Used exclusively for legacy/stable replays (`classic && classic_slider_behaviour`)
//! so `EndTime` and repeat timings match osu!stable's `float32` polyline
//! truncation and `math87` segment-length accumulation rather than osu!lazer's
//! idealized `expected_distance / velocity` formula.

use crate::path::{PathType, SliderPath, SplineType};
use crate::vec2::Vec2;

const OSU_PI: f32 = 3.14159274;
const PLAYFIELD_BASE_HEIGHT: f32 = 384.0;
const MAX_PATH_LENGTH: f64 = 100_000.0;
const MIN_PART_WIDTH: f64 = 0.0001;
const BEZIER_QUANTIZATIONSQ: f32 = 0.25;
const CATMULL_DETAIL: usize = 50;
const CIRARC_DETAIL: f32 = 0.125;

#[derive(Clone, Copy, Debug)]
pub(crate) struct StablePathLine {
    pub time1: i64,
    pub time2: i64,
    pub p1: Vec2,
    pub p2: Vec2,
}

pub(crate) struct StableSliderTiming {
    pub end_time: f64,
    pub tail_end_time: f64,
    pub repeat_times: Vec<f64>,
    pub score_path: Vec<StablePathLine>,
}

#[inline]
fn add87(a: f32, b: f32) -> f32 {
    (a as f64 + b as f64) as f32
}

#[inline]
pub(crate) fn mul87(a: f32, b: f32) -> f32 {
    (a as f64 * b as f64) as f32
}

#[inline]
pub(crate) fn dst_sq87(a: Vec2, b: Vec2) -> f32 {
    let x = (b.x - a.x) as f64;
    let y = (b.y - a.y) as f64;
    (x * x + y * y) as f32
}

#[inline]
fn lensq87(v: Vec2) -> f32 {
    let x = v.x as f64;
    let y = v.y as f64;
    (x * x + y * y) as f32
}

#[inline]
fn dst87(a: Vec2, b: Vec2) -> f32 {
    let x = (b.x - a.x) as f64;
    let y = (b.y - a.y) as f64;
    (x * x + y * y).sqrt() as f32
}

#[inline]
fn nor87(v: Vec2) -> Vec2 {
    let len_sq = (v.x as f64) * (v.x as f64) + (v.y as f64) * (v.y as f64);
    if (len_sq as f32) < 1e-6 {
        return v;
    }
    let len = len_sq.sqrt() as f32;
    Vec2::new(v.x / len, v.y / len)
}

#[inline]
fn is_straight_line_32(a: Vec2, b: Vec2, c: Vec2) -> bool {
    ((b.y - a.y) * (c.x - a.x) - (b.x - a.x) * (c.y - a.y)).abs() < 0.001
}

fn process_linear_stable(points: &[Vec2]) -> Vec<Vec2> {
    let mut out = Vec::with_capacity(points.len());
    for i in 0..points.len() {
        if i + 1 < points.len() && points[i] == points[i + 1] {
            continue;
        }
        out.push(points[i]);
    }
    out
}

fn approximate_circular_arc_stable(a: Vec2, b: Vec2, c: Vec2, detail: f32) -> Vec<Vec2> {
    if is_straight_line_32(a, b, c) {
        return vec![a, b, c];
    }

    let a1 = (a.x as f64, a.y as f64);
    let b1 = (b.x as f64, b.y as f64);
    let c1 = (c.x as f64, c.y as f64);

    let d = (2.0 * (a1.0 * (b1.1 - c1.1) + b1.0 * (c1.1 - a1.1) + c1.0 * (a1.1 - b1.1))) as f32;
    if d == 0.0 || !d.is_finite() {
        return vec![a, b, c];
    }

    let a_sq = lensq87(a) as f64;
    let b_sq = lensq87(b) as f64;
    let c_sq = lensq87(c) as f64;

    let centre = Vec2::new(
        ((a_sq * (b1.1 - c1.1) + b_sq * (c1.1 - a1.1) + c_sq * (a1.1 - b1.1)) / d as f64) as f32,
        ((a_sq * (c1.0 - b1.0) + b_sq * (a1.0 - c1.0) + c_sq * (b1.0 - a1.0)) / d as f64) as f32,
    );

    let r_s = dst87(a, centre);
    let ct_at = |pt: Vec2| (pt.y as f64 - centre.y as f64).atan2(pt.x as f64 - centre.x as f64);

    let t_initial = ct_at(a);
    let mut t_mid = ct_at(b);
    let mut t_final = ct_at(c);

    while t_mid < t_initial {
        t_mid += 2.0 * OSU_PI as f64;
    }
    while t_final < t_initial {
        t_final += 2.0 * OSU_PI as f64;
    }
    if t_mid > t_final {
        t_final -= 2.0 * OSU_PI as f64;
    }

    let segs_f = ((t_final - t_initial) * r_s as f64).abs() * detail as f64;
    if !segs_f.is_finite() || segs_f > 200_000.0 {
        return vec![a, b, c];
    }
    let segments = segs_f as i32;
    let mut pts = vec![Vec2::ZERO; (segments + 1).max(2) as usize];
    pts[0] = a;
    pts[segments.max(1) as usize] = c;

    for i in 1..segments {
        let t = i as f64 / segments as f64;
        let theta = t_final * t + t_initial * (1.0 - t);
        pts[i as usize] = Vec2::new(
            add87((theta.cos() * r_s as f64) as f32, centre.x),
            add87((theta.sin() * r_s as f64) as f32, centre.y),
        );
    }

    pts
}

fn bezier_is_flat_enough(control_points: &[Vec2]) -> bool {
    for i in 1..control_points.len().saturating_sub(1) {
        let v = control_points[i - 1] - control_points[i] * 2.0 + control_points[i + 1];
        if v.x * v.x + v.y * v.y > BEZIER_QUANTIZATIONSQ {
            return false;
        }
    }
    true
}

fn bezier_subdivide(
    control_points: &[Vec2],
    l: &mut [Vec2],
    r: &mut [Vec2],
    midpoints: &mut [Vec2],
) {
    let count = control_points.len();
    midpoints[..count].copy_from_slice(control_points);

    for i in 0..count {
        l[i] = midpoints[0];
        r[count - i - 1] = midpoints[count - i - 1];

        for j in 0..count - i - 1 {
            midpoints[j] = (midpoints[j] + midpoints[j + 1]) * 0.5;
        }
    }
}

fn approximate_bezier_stable(control_points: &[Vec2]) -> Option<Vec<Vec2>> {
    let count = control_points.len();
    if count == 0 {
        return Some(Vec::new());
    }
    if count == 1 {
        return Some(vec![control_points[0]]);
    }
    if count == 2 {
        return Some(vec![control_points[0], control_points[1]]);
    }

    let mut control_distance = 0.0f32;
    for i in 1..count {
        control_distance += Vec2::distance(control_points[i - 1], control_points[i]);
    }
    if !control_distance.is_finite() || control_distance >= (2.0 * MAX_PATH_LENGTH) as f32 {
        return None;
    }

    let mut output = Vec::new();
    let mut to_flatten: Vec<Vec<Vec2>> = vec![control_points.to_vec()];
    let mut free_buffers: Vec<Vec<Vec2>> = Vec::new();
    let mut buf1 = vec![Vec2::ZERO; count];
    let mut buf2 = vec![Vec2::ZERO; count * 2 - 1];
    let mut midpoints = vec![Vec2::ZERO; count];

    while let Some(mut parent) = to_flatten.pop() {
        if bezier_is_flat_enough(&parent) {
            bezier_subdivide(&parent, &mut buf2, &mut buf1, &mut midpoints);
            for i in 0..count - 1 {
                buf2[count + i] = buf1[i + 1];
            }
            output.push(parent[0]);
            for i in 1..count - 1 {
                let index = 2 * i;
                let p = (buf2[index - 1] + buf2[index] * 2.0 + buf2[index + 1]) * 0.25;
                output.push(p);
            }
            free_buffers.push(parent);
            continue;
        }

        let mut right_child = free_buffers
            .pop()
            .unwrap_or_else(|| vec![Vec2::ZERO; count]);
        bezier_subdivide(&parent, &mut buf2, &mut right_child, &mut midpoints);

        parent.copy_from_slice(&buf2[..count]);
        to_flatten.push(right_child);
        to_flatten.push(parent);
    }

    output.push(control_points[count - 1]);
    Some(output)
}

fn catmull_find_point(v1: Vec2, v2: Vec2, v3: Vec2, v4: Vec2, t: f32) -> Vec2 {
    let t2 = t * t;
    let t3 = t * t2;
    Vec2::new(
        0.5 * (2.0 * v2.x
            + (-v1.x + v3.x) * t
            + (2.0 * v1.x - 5.0 * v2.x + 4.0 * v3.x - v4.x) * t2
            + (-v1.x + 3.0 * v2.x - 3.0 * v3.x + v4.x) * t3),
        0.5 * (2.0 * v2.y
            + (-v1.y + v3.y) * t
            + (2.0 * v1.y - 5.0 * v2.y + 4.0 * v3.y - v4.y) * t2
            + (-v1.y + 3.0 * v2.y - 3.0 * v3.y + v4.y) * t3),
    )
}

fn process_catmull_stable(points: &[Vec2]) -> Vec<Vec2> {
    let mut out = Vec::new();
    for i in 0..points.len().saturating_sub(1) {
        let p1 = if i >= 1 { points[i - 1] } else { points[i] };
        let p2 = points[i];
        let p3 = if i + 1 < points.len() {
            points[i + 1]
        } else {
            p2 + (p2 - p1)
        };
        let p4 = if i + 2 < points.len() {
            points[i + 2]
        } else {
            p3 + (p3 - p2)
        };
        for k in 0..=CATMULL_DETAIL {
            out.push(catmull_find_point(p1, p2, p3, p4, k as f32 / CATMULL_DETAIL as f32));
        }
    }
    out
}

fn process_sub_segment_stable(segment: &[Vec2], path_type: PathType) -> Option<Vec<Vec2>> {
    match path_type.spline {
        SplineType::Linear => Some(process_linear_stable(segment)),
        SplineType::PerfectCurve => {
            if segment.len() > 3 {
                approximate_bezier_stable(segment)
            } else if segment.len() < 3 || is_straight_line_32(segment[0], segment[1], segment[2]) {
                Some(process_linear_stable(segment))
            } else {
                Some(approximate_circular_arc_stable(
                    segment[0],
                    segment[1],
                    segment[2],
                    CIRARC_DETAIL,
                ))
            }
        }
        SplineType::Bezier | SplineType::BSpline => approximate_bezier_stable(segment),
        SplineType::Catmull => Some(process_catmull_stable(segment)),
    }
}

/// Computes osu!stable slider `EndTime` and repeat timings using `danser-go`'s
/// `NewMultiCurveT` + `calculateFollowPointsStable`.
pub(crate) fn compute_stable_slider_timing(
    start_time: f64,
    pos: Vec2,
    path: &SliderPath,
    velocity: f64,
    span_count: usize,
    hard_rock: bool,
    fallback_end_time: f64,
) -> StableSliderTiming {
    let fallback = || {
        let end = fallback_end_time.trunc();
        StableSliderTiming {
            end_time: end,
            tail_end_time: end,
            repeat_times: Vec::new(),
            score_path: Vec::new(),
        }
    };

    if path.control_points.is_empty() || span_count == 0 || !velocity.is_finite() || velocity <= 0.0 {
        return fallback();
    }

    // Reconstruct unreflected absolute control points so `float32` ULPs match
    // osu!stable / `danser-go` (e.g. `(248.4, 179.5)` rather than `(34.4, 10.5)`).
    let orig_head = if hard_rock {
        Vec2::new(pos.x, PLAYFIELD_BASE_HEIGHT - pos.y)
    } else {
        pos
    };
    let abs_points: Vec<Vec2> = path
        .control_points
        .iter()
        .map(|cp| {
            let rel = if hard_rock {
                Vec2::new(cp.position.x, -cp.position.y)
            } else {
                cp.position
            };
            orig_head + rel
        })
        .collect();

    let mut lines: Vec<(Vec2, Vec2)> = Vec::new();
    let mut start = 0usize;
    for i in 0..path.control_points.len() {
        if path.control_points[i].kind.is_none() && i + 1 < path.control_points.len() {
            continue;
        }
        let segment = &abs_points[start..=i];
        let seg_type = path.control_points[start].kind.unwrap_or(PathType::LINEAR);
        if segment.len() >= 2 {
            let Some(pts) = process_sub_segment_stable(segment, seg_type) else {
                return fallback();
            };
            for j in 0..pts.len().saturating_sub(1) {
                lines.push((pts[j], pts[j + 1]));
            }
        }
        start = i;
    }

    if lines.is_empty() {
        return fallback();
    }

    let mut length64 = 0.0f64;
    for &(p1, p2) in &lines {
        length64 += dst87(p1, p2) as f64;
    }

    let desired_len = path.expected_distance.unwrap_or(0.0).min(MAX_PATH_LENGTH);
    if length64 > 0.0 && desired_len != 0.0 {
        let mut diff = length64 - desired_len;
        while let Some((p1, p2)) = lines.last().copied() {
            let l87 = dst87(p1, p2);
            if (l87 as f64) > diff + MIN_PART_WIDTH {
                if p1 != p2 {
                    let nor = nor87(p2 - p1);
                    let scl = l87 - diff as f32;
                    let pt = Vec2::new(p1.x + mul87(nor.x, scl), p1.y + mul87(nor.y, scl));
                    *lines.last_mut().unwrap() = (p1, pt);
                }
                break;
            }
            diff -= l87 as f64;
            lines.pop();
        }
    }

    if lines.is_empty() {
        return fallback();
    }

    // Re-measure custom lengths per trimmed segment (`multicurve.go:174-177`).
    let mut custom_lengths = Vec::with_capacity(lines.len());
    length64 = 0.0;
    for &(p1, p2) in &lines {
        let prev_l = length64;
        length64 += dst87(p1, p2) as f64;
        custom_lengths.push(length64 - prev_l);
    }

    // Accumulate `EndTime` per segment (`slider.go:466-499`) and total float32
    // scoring distance separately so `SliderEnd` (`tail_end_time - 36`) matches
    // osu!stable's `StartTime + floor(float32(scoringLengthTotal) / velocity)`
    // even when segment-summed `EndTime` differs by 1ms.
    let mut cur_time = start_time;
    let mut end_time = start_time.floor();
    let mut total_sd = 0.0f64;
    let mut repeat_times = Vec::with_capacity(span_count.saturating_sub(1));
    let mut score_path = Vec::with_capacity(lines.len().saturating_mul(span_count));
    for span in 0..span_count {
        let reverse = span % 2 == 1;
        if reverse {
            for (&(p1, p2), &cl) in lines.iter().zip(custom_lengths.iter()).rev() {
                let clf = cl as f32 as f64;
                let progress = clf / velocity;
                score_path.push(StablePathLine {
                    time1: cur_time as i64,
                    time2: (cur_time + progress) as i64,
                    p1: p2,
                    p2: p1,
                });
                cur_time += progress;
                end_time = cur_time.floor();
                total_sd += clf;
            }
        } else {
            for (&(p1, p2), &cl) in lines.iter().zip(custom_lengths.iter()) {
                let clf = cl as f32 as f64;
                let progress = clf / velocity;
                score_path.push(StablePathLine {
                    time1: cur_time as i64,
                    time2: (cur_time + progress) as i64,
                    p1,
                    p2,
                });
                cur_time += progress;
                end_time = cur_time.floor();
                total_sd += clf;
            }
        }
        if span + 1 < span_count {
            let rt = start_time + ((total_sd as f32 as f64) / velocity).floor();
            repeat_times.push(rt);
        }
    }
    let tail_end_time = start_time + ((total_sd as f32 as f64) / velocity).floor();

    StableSliderTiming {
        end_time,
        tail_end_time,
        repeat_times,
        score_path,
    }
}

/// Evaluates the osu!stable slider ball position along `score_path` and applies
/// HardRock reflection and stable stack offset (`danser-go` `Slider.PositionAt`
/// + `objects.ModifyPosition`).
pub(crate) fn stable_score_path_position(
    score_path: &[StablePathLine],
    time: f64,
    hard_rock: bool,
    stack_height: i32,
    stable_radius: f32,
) -> Option<Vec2> {
    if score_path.is_empty() {
        return None;
    }

    let idx = score_path.partition_point(|seg| (seg.time2 as f64) < time);
    let seg = &score_path[idx.min(score_path.len() - 1)];

    let mut pos = if seg.time2 <= seg.time1 {
        seg.p2
    } else {
        let clamped = time.clamp(seg.time1 as f64, seg.time2 as f64);
        let frac = (clamped - seg.time1 as f64) as f32 / (seg.time2 - seg.time1) as f32;
        Vec2::new(
            (seg.p2.x - seg.p1.x) * frac + seg.p1.x,
            (seg.p2.y - seg.p1.y) * frac + seg.p1.y,
        )
    };

    if hard_rock {
        pos.y = PLAYFIELD_BASE_HEIGHT - pos.y;
    }

    let stack_offset = stack_height as f32 * stable_radius / 10.0;
    Some(Vec2::new(pos.x - stack_offset, pos.y - stack_offset))
}
