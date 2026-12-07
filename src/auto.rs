//! Autoplay / Autopilot replay generator (line-accurate port of
//! `osu.Game.Rulesets.Osu.Replays.OsuAutoGenerator` and `OsuAutoGeneratorBase`).

use crate::engine::{HitWindows, MISS_WINDOW};
use crate::process::{ProcKind, ProcObject, ProcessedBeatmap};
use crate::replay::ReplayFrame;
use crate::score::HitResult;
use crate::vec2::Vec2;

pub const KEY_UP_DELAY: f64 = 50.0;
pub const MIN_FRAME_SEPARATION_FOR_ALTERNATING: f64 = 266.0;
pub const SPIN_RADIUS: f32 = 50.0;

const SPINNER_CENTRE: Vec2 = Vec2 { x: 256.0, y: 192.0 };
const SIXTY_FRAME_TIME: f64 = 1000.0 / 60.0;

#[derive(Clone, Copy)]
enum AutoEasing {
    In,
    Out,
    InOutCubic,
}

#[derive(Clone)]
struct AutoFrame {
    frame: ReplayFrame,
    is_key_up: bool,
}

impl AutoFrame {
    fn new(time: f64, pos: Vec2, left: bool, right: bool, is_key_up: bool) -> Self {
        Self {
            frame: ReplayFrame {
                time,
                position: (pos.x, pos.y),
                left,
                right,
                smoke: false,
            },
            is_key_up,
        }
    }

    fn pos(&self) -> Vec2 {
        Vec2::new(self.frame.position.0, self.frame.position.1)
    }

    fn set_pos(&mut self, p: Vec2) {
        self.frame.position = (p.x, p.y);
    }

    fn has_any_action(&self) -> bool {
        self.frame.left || self.frame.right
    }
}

fn apply_easing(easing: AutoEasing, time: f64) -> f64 {
    match easing {
        AutoEasing::In => time * time,
        AutoEasing::Out => time * (2.0 - time),
        AutoEasing::InOutCubic => {
            if time < 0.5 {
                time * time * time * 4.0
            } else {
                let t = time - 1.0;
                t * t * t * 4.0 + 1.0
            }
        }
    }
}

/// Port of `Interpolation.GenericInterpolation<TEasing>.ValueAt(double time, Vector2 val1, Vector2 val2, ...)`.
fn interpolate_vec2(time: f64, val1: Vec2, val2: Vec2, start_time: f64, end_time: f64, easing: AutoEasing) -> Vec2 {
    let current = (time - start_time) as f32;
    let duration = (end_time - start_time) as f32;
    if duration == 0.0 || current == 0.0 {
        return val1;
    }
    let t = apply_easing(easing, (current / duration) as f64) as f32;
    val1 + (val2 - val1) * t
}

fn stacked_end_position(obj: &ProcObject) -> Vec2 {
    obj.end_position + obj.stack_offset()
}

fn slider_stacked_position_at(obj: &ProcObject, progress: f64) -> Vec2 {
    let base = obj.stacked_position();
    match &obj.kind {
        ProcKind::Slider { path, span_count, .. } => {
            let sc = *span_count as f64;
            let mut p = (progress * sc) % 1.0;
            let span = (progress * sc) as i32;
            if span % 2 == 1 {
                p = 1.0 - p;
            }
            base + path.position_at(p)
        }
        _ => base,
    }
}

fn find_insertion_index(frames: &[AutoFrame], time: f64) -> usize {
    let idx = frames.partition_point(|f| f.frame.time <= time);
    idx
}

fn add_frame(frames: &mut Vec<AutoFrame>, frame: AutoFrame) {
    let idx = find_insertion_index(frames, frame.frame.time);
    frames.insert(idx, frame);
}

/// Port of `OsuAutoGenerator.Generate()`.
pub fn generate_auto_replay(
    beatmap: &ProcessedBeatmap,
    rate: f64,
    delayed_movements: bool,
) -> Vec<ReplayFrame> {
    generate_from_objects(&beatmap.objects, beatmap.difficulty.od as f64, rate, delayed_movements)
}

pub(crate) fn generate_from_objects(
    objects: &[ProcObject],
    od: f64,
    rate: f64,
    delayed_movements: bool,
) -> Vec<ReplayFrame> {
    if objects.is_empty() {
        return Vec::new();
    }

    let default_windows = HitWindows::from_od(od);
    let preferred_easing = if delayed_movements {
        AutoEasing::InOutCubic
    } else {
        AutoEasing::Out
    };

    let apply_mods_to_time_delta = |start: f64, end: f64| -> f64 { (end - start) / rate };
    let apply_mods_to_rate = |v: f64| -> f64 { v * rate };
    let get_frame_delay = || -> f64 { SIXTY_FRAME_TIME * rate };

    let mut frames: Vec<AutoFrame> = Vec::new();
    let mut button_index: i32 = 0;

    add_frame(
        &mut frames,
        AutoFrame::new(objects[0].start_time - 1500.0, Vec2::new(256.0, 500.0), false, false, false),
    );

    for (i, h) in objects.iter().enumerate() {
        if delayed_movements && i > 0 {
            let prev = &objects[i - 1];
            add_delayed_movements(&mut frames, h, prev, &default_windows);
        }

        let mut start_position = h.stacked_position();
        let mut easing = preferred_easing;
        let mut spinner_direction: f32 = -1.0;

        if let ProcKind::Spinner { spins_required, .. } = h.kind {
            if spins_required == 0 {
                continue;
            }
            let prev_pos = frames.last().unwrap().pos();
            (start_position, spinner_direction) = calc_spinner_start_pos_and_direction(prev_pos);
            let spin_centre_offset = SPINNER_CENTRE - prev_pos;
            if spin_centre_offset.length() > SPIN_RADIUS {
                easing = AutoEasing::In;
            }
        }

        if !frames.is_empty() {
            // moveToHitObject
            let mut last_frame = frames.last().unwrap().clone();
            let reaction_time = apply_mods_to_rate(100.0);
            let wait_time = h.start_time - (h.time_preempt - reaction_time).max(0.0);
            let mut has_waited = false;

            if wait_time > last_frame.frame.time {
                last_frame = AutoFrame::new(
                    wait_time,
                    last_frame.pos(),
                    last_frame.frame.left,
                    last_frame.frame.right,
                    false,
                );
                has_waited = true;
                add_frame(&mut frames, last_frame.clone());
            }

            let time_difference = apply_mods_to_time_delta(last_frame.frame.time, h.start_time);
            let last_last_pos = if frames.len() >= 2 {
                Some((frames[frames.len() - 2].frame.time, frames[frames.len() - 2].pos()))
            } else {
                None
            };

            if time_difference >= 0.0 {
                if last_frame.is_key_up && !has_waited {
                    if let Some((ll_time, ll_pos)) = last_last_pos {
                        let new_pos = interpolate_vec2(
                            last_frame.frame.time,
                            last_frame.pos(),
                            start_position,
                            ll_time,
                            h.start_time,
                            easing,
                        );
                        let _ = ll_pos; // C# uses lastFrame.Position as val1 and lastLastFrame.Time as startTime
                        last_frame.set_pos(new_pos);
                        frames.last_mut().unwrap().set_pos(new_pos);
                    }
                }

                let last_position = last_frame.pos();
                let step = get_frame_delay();
                let mut time = last_frame.frame.time + step;
                while time < h.start_time {
                    let current_position = interpolate_vec2(
                        time,
                        last_position,
                        start_position,
                        last_frame.frame.time,
                        h.start_time,
                        easing,
                    );
                    add_frame(
                        &mut frames,
                        AutoFrame::new(
                            (time as i32) as f64,
                            current_position,
                            last_frame.frame.left,
                            last_frame.frame.right,
                            false,
                        ),
                    );
                    time += step;
                }
            }

            if time_difference >= 0.0 && time_difference < MIN_FRAME_SEPARATION_FOR_ALTERNATING {
                button_index += 1;
            } else {
                button_index = 0;
            }
        }

        // addHitObjectClickFrames
        let mut use_left = button_index % 2 == 0;
        let start_frame_time = h.start_time;
        let h_end_time = h.end_time + KEY_UP_DELAY;
        let end_delay = if h.is_spinner() { 1.0 } else { 0.0 };
        let mut end_frame = AutoFrame::new(
            h_end_time + end_delay,
            stacked_end_position(h),
            false,
            false,
            true,
        );

        let index = find_insertion_index(&frames, start_frame_time) as isize - 1;
        if index >= 0 {
            let idx = index as usize;
            let prev_left = frames[idx].frame.left;
            let prev_right = frames[idx].frame.right;
            if prev_left || prev_right {
                if (use_left && prev_left) || (!use_left && prev_right) {
                    use_left = !use_left;
                }

                let end_index = find_insertion_index(&frames, end_frame.frame.time);
                if idx + 1 < frames.len() && end_index > idx + 1 {
                    frames.drain((idx + 1)..end_index);
                }

                let len = frames.len();
                for j in (idx + 1)..len {
                    let same_prev = frames[j].frame.left == prev_left && frames[j].frame.right == prev_right;
                    if j + 1 < len || same_prev {
                        frames[j].frame.left = use_left;
                        frames[j].frame.right = !use_left;
                    }
                }
            }
        }

        add_frame(
            &mut frames,
            AutoFrame::new(start_frame_time, start_position, use_left, !use_left, false),
        );

        // 0.05 rad/ms, or ~477 RPM
        let spin_rpm: f32 = 0.05 / (2.0 * std::f32::consts::PI) * 60000.0;
        let rads_per_ms: f32 = (spin_rpm * 360.0).to_radians() / 60000.0;

        match &h.kind {
            ProcKind::Spinner { .. } => {
                let difference = start_position - SPINNER_CENTRE;
                let radius = difference.length();
                let mut angle = if radius == 0.0 {
                    0.0
                } else {
                    difference.y.atan2(difference.x)
                };

                let mut previous_frame = h.start_time;
                let step = get_frame_delay();
                let mut next_frame = h.start_time + step;
                while next_frame < h.end_time {
                    let t_delta = apply_mods_to_time_delta(previous_frame, next_frame) * spinner_direction as f64;
                    angle += (t_delta as f32) * rads_per_ms;
                    let pos = SPINNER_CENTRE + circle_position(angle as f64, SPIN_RADIUS as f64);
                    add_frame(
                        &mut frames,
                        AutoFrame::new((next_frame as i32) as f64, pos, use_left, !use_left, false),
                    );
                    previous_frame = next_frame;
                    next_frame += step;
                }

                let t_delta = apply_mods_to_time_delta(previous_frame, h.end_time) * spinner_direction as f64;
                angle += (t_delta as f32) * rads_per_ms;
                let end_position = SPINNER_CENTRE + circle_position(angle as f64, SPIN_RADIUS as f64);
                add_frame(
                    &mut frames,
                    AutoFrame::new(h.end_time, end_position, use_left, !use_left, false),
                );
                end_frame.set_pos(end_position);
            }
            ProcKind::Slider { duration, .. } => {
                let step = get_frame_delay();
                let mut j = step;
                while j < *duration {
                    let pos = slider_stacked_position_at(h, j / *duration);
                    add_frame(
                        &mut frames,
                        AutoFrame::new(h.start_time + j, pos, use_left, !use_left, false),
                    );
                    j += step;
                }
                add_frame(
                    &mut frames,
                    AutoFrame::new(h.end_time, stacked_end_position(h), use_left, !use_left, false),
                );
            }
            ProcKind::Circle => {}
        }

        if let Some(last) = frames.last() {
            if last.frame.time <= end_frame.frame.time {
                add_frame(&mut frames, end_frame);
            }
        }
    }

    let _ = AutoFrame::has_any_action;
    frames.into_iter().map(|f| f.frame).collect()
}

fn add_delayed_movements(
    frames: &mut Vec<AutoFrame>,
    h: &ProcObject,
    prev: &ProcObject,
    default_windows: &HitWindows,
) {
    let end_time = prev.end_time;
    let (win_miss, win_meh, win_ok) = match &h.kind {
        ProcKind::Circle | ProcKind::Spinner { .. } => (
            MISS_WINDOW,
            default_windows.window_for(HitResult::Meh),
            default_windows.window_for(HitResult::Ok),
        ),
        ProcKind::Slider { .. } => (0.0, 0.0, 0.0), // SliderTailCircle has HitWindows.Empty
    };

    if h.start_time - win_miss > end_time + win_meh + 50.0 {
        if !prev.is_spinner() && h.start_time - end_time < 1000.0 {
            add_frame(
                frames,
                AutoFrame::new(end_time + win_meh, stacked_end_position(prev), false, false, false),
            );
        }
        if !h.is_spinner() {
            add_frame(
                frames,
                AutoFrame::new(h.start_time - win_miss, h.stacked_position(), false, false, false),
            );
        }
    } else if h.start_time - win_meh > end_time + win_meh + 50.0 {
        if !prev.is_spinner() && h.start_time - end_time < 1000.0 {
            add_frame(
                frames,
                AutoFrame::new(end_time + win_meh, stacked_end_position(prev), false, false, false),
            );
        }
        if !h.is_spinner() {
            add_frame(
                frames,
                AutoFrame::new(h.start_time - win_meh, h.stacked_position(), false, false, false),
            );
        }
    } else if h.start_time - win_ok > end_time + win_ok + 50.0 {
        if !prev.is_spinner() && h.start_time - end_time < 1000.0 {
            add_frame(
                frames,
                AutoFrame::new(end_time + win_ok, stacked_end_position(prev), false, false, false),
            );
        }
        if !h.is_spinner() {
            add_frame(
                frames,
                AutoFrame::new(h.start_time - win_ok, h.stacked_position(), false, false, false),
            );
        }
    }
}

fn calc_spinner_start_pos_and_direction(prev_pos: Vec2) -> (Vec2, f32) {
    let mut spin_centre_offset = SPINNER_CENTRE - prev_pos;
    let dist_from_centre = spin_centre_offset.length();
    let dist_to_tangent_point =
        (dist_from_centre * dist_from_centre - SPIN_RADIUS * SPIN_RADIUS).sqrt();

    if dist_from_centre > SPIN_RADIUS {
        let angle = (SPIN_RADIUS / dist_from_centre).asin();
        let spinner_direction = if angle > 0.0 { -1.0 } else { 1.0 };

        // Matches C# sequential X then Y update in OsuAutoGenerator.cs:208-209.
        spin_centre_offset.x =
            spin_centre_offset.x * angle.cos() - spin_centre_offset.y * angle.sin();
        spin_centre_offset.y =
            spin_centre_offset.x * angle.sin() + spin_centre_offset.y * angle.cos();

        spin_centre_offset = spin_centre_offset.normalized() * dist_to_tangent_point;
        (prev_pos + spin_centre_offset, spinner_direction)
    } else if dist_from_centre > 0.0 {
        let start_position = SPINNER_CENTRE - spin_centre_offset * (SPIN_RADIUS / dist_from_centre);
        (start_position, 1.0)
    } else {
        let start_position = SPINNER_CENTRE + Vec2::new(0.0, -SPIN_RADIUS);
        (start_position, 1.0)
    }
}

fn circle_position(t: f64, radius: f64) -> Vec2 {
    Vec2::new((t.cos() * radius) as f32, (t.sin() * radius) as f32)
}
